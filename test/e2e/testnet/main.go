// Command testnet runs a tailnet for the tests in test/e2e: a control server, a
// DERP relay, the two Tailscale API calls that federation.js makes, and one
// real device, "peer", that the tests act through.
//
// It writes its addresses to stdout as one line of JSON and runs until stdin is
// closed.
package main

import (
	"context"
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/tls"
	"crypto/x509"
	"crypto/x509/pkix"
	"encoding/json"
	"encoding/pem"
	"errors"
	"flag"
	"fmt"
	"io"
	"log"
	"math/big"
	"net"
	"net/http"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"time"

	"tailscale.com/derp/derpserver"
	"tailscale.com/tailcfg"
	"tailscale.com/tsnet"
	"tailscale.com/tstest/integration/testcontrol"
	"tailscale.com/types/key"
)

// reusableKey is an auth key that any number of nodes can log in with.
const reusableKey = "tskey-auth-reusable"

func main() {
	approval := flag.Bool("approval", false, "make devices wait for approval")
	flag.Parse()
	dir, err := os.MkdirTemp("", "testnet")
	check(err)

	relay := newRelay(dir)
	relay.start()

	ln, err := net.Listen("tcp", "127.0.0.1:0")
	check(err)
	url := "http://" + ln.Addr().String()
	api := &api{clients: map[string]*client{}, keys: map[string]string{}, lose: map[string]bool{}}
	control := &testcontrol.Server{
		Logf:               func(string, ...any) {},
		ExplicitBaseURL:    url,
		RequireAuth:        true,
		RequireMachineAuth: *approval,
		AuthKeyOK:          api.useKey,
		TagOwners:          map[string][]string{}, // non-nil: nodes get the tags they ask for
		MagicDNSDomain:     "tail.test",
		DNSConfig:          &tailcfg.DNSConfig{Proxied: true, Domains: []string{"tail.test"}},
		DERPMap: &tailcfg.DERPMap{Regions: map[tailcfg.DERPRegionID]*tailcfg.DERPRegion{1: {
			RegionID: 1, RegionCode: "test", Nodes: []*tailcfg.DERPNode{{
				Name: "1", RegionID: 1, HostName: "localhost", IPv4: "127.0.0.1", IPv6: "none",
				DERPPort: relay.port, STUNPort: -1, InsecureForTests: true,
			}},
		}}},
	}

	mux := http.NewServeMux()
	mux.Handle("/", control)
	api.handle(mux)
	peer := &peer{}
	peer.handle(mux)
	mux.HandleFunc("/test/relay", func(w http.ResponseWriter, r *http.Request) {
		if r.FormValue("on") == "false" {
			relay.stop()
		} else {
			relay.start()
		}
	})
	mux.HandleFunc("/test/nodes", func(w http.ResponseWriter, r *http.Request) {
		nodes := []map[string]any{}
		for _, n := range control.AllNodes() {
			if n.Hostinfo.Hostname() == r.FormValue("hostname") {
				nodes = append(nodes, map[string]any{"tags": n.Tags, "ipv6": n.Addresses[1].Addr()})
			}
		}
		json.NewEncoder(w).Encode(nodes)
	})
	mux.HandleFunc("/test/delete", func(w http.ResponseWriter, r *http.Request) {
		fmt.Fprint(w, control.DeleteNodes(r.FormValue("hostname")))
	})
	mux.HandleFunc("/test/visit", func(w http.ResponseWriter, r *http.Request) {
		fmt.Fprint(w, control.CompleteAuth(r.FormValue("loginURL")))
	})
	go func() { check(http.Serve(ln, mux)) }()

	if !*approval {
		peer.start(url, filepath.Join(dir, "peer"))
	}
	json.NewEncoder(os.Stdout).Encode(map[string]string{"url": url, "ca": relay.ca, "authKey": reusableKey})
	io.Copy(io.Discard, os.Stdin)
	os.RemoveAll(dir)
}

func check(err error) {
	if err != nil {
		log.Fatal(err)
	}
}

// ---- Tailscale API ---------------------------------------------------------

type client struct {
	Exchanges int      `json:"exchanges"` // of an OIDC token, including refused ones
	JWTs      []string `json:"jwts"`
	Keys      []any    `json:"keys"` // the capabilities asked for
	Refuse    int      `json:"-"`    // how many more exchanges to refuse
}

type api struct {
	mu      sync.Mutex
	clients map[string]*client
	keys    map[string]string // single-use auth key -> node key that used it, or ""
	lose    map[string]bool   // hostnames that won't hear of their next login
}

func (a *api) client(id string) *client {
	if a.clients[id] == nil {
		a.clients[id] = &client{JWTs: []string{}, Keys: []any{}}
	}
	return a.clients[id]
}

// useKey is testcontrol's AuthKeyOK.
func (a *api) useKey(r *tailcfg.RegisterRequest) error {
	a.mu.Lock()
	defer a.mu.Unlock()
	if r.Auth.AuthKey == reusableKey {
		return nil
	}
	node := r.NodeKey.String()
	if usedBy, ok := a.keys[r.Auth.AuthKey]; !ok || (usedBy != "" && usedBy != node) {
		return errors.New("invalid key")
	}
	a.keys[r.Auth.AuthKey] = node
	if a.lose[r.Hostinfo.Hostname] {
		delete(a.lose, r.Hostinfo.Hostname)
		return errors.New("the reply got lost")
	}
	return nil
}

func (a *api) handle(mux *http.ServeMux) {
	locked := func(h http.HandlerFunc) http.HandlerFunc {
		return func(w http.ResponseWriter, r *http.Request) {
			a.mu.Lock()
			defer a.mu.Unlock()
			h(w, r)
		}
	}
	mux.HandleFunc("POST /api/v2/oauth/token-exchange", locked(func(w http.ResponseWriter, r *http.Request) {
		id := r.PostFormValue("client_id")
		c := a.client(id)
		c.Exchanges++
		c.JWTs = append(c.JWTs, r.PostFormValue("jwt"))
		if c.Refuse > 0 {
			c.Refuse--
			http.Error(w, "subject does not match", http.StatusForbidden)
			return
		}
		json.NewEncoder(w).Encode(map[string]string{"access_token": "token-of-" + id})
	}))
	mux.HandleFunc("POST /api/v2/tailnet/-/keys", locked(func(w http.ResponseWriter, r *http.Request) {
		id, ok := strings.CutPrefix(r.Header.Get("Authorization"), "Bearer token-of-")
		var body struct {
			Capabilities struct{ Devices struct{ Create any } }
		}
		if err := json.NewDecoder(r.Body).Decode(&body); err != nil || !ok {
			http.Error(w, "bad request", http.StatusBadRequest)
			return
		}
		c := a.client(id)
		c.Keys = append(c.Keys, body.Capabilities.Devices.Create)
		k := fmt.Sprintf("tskey-auth-%d", len(a.keys))
		a.keys[k] = ""
		json.NewEncoder(w).Encode(map[string]string{"key": k})
	}))
	mux.HandleFunc("/test/client", locked(func(w http.ResponseWriter, r *http.Request) {
		json.NewEncoder(w).Encode(a.client(r.FormValue("id")))
	}))
	mux.HandleFunc("/test/refuse", locked(func(w http.ResponseWriter, r *http.Request) {
		a.client(r.FormValue("id")).Refuse, _ = strconv.Atoi(r.FormValue("times"))
	}))
	mux.HandleFunc("/test/lose", locked(func(w http.ResponseWriter, r *http.Request) {
		a.lose[r.FormValue("hostname")] = true
	}))
}

// ---- The peer --------------------------------------------------------------

type peer struct{ ts *tsnet.Server }

func (p *peer) start(controlURL, dir string) {
	p.ts = &tsnet.Server{Hostname: "peer", ControlURL: controlURL, AuthKey: reusableKey, Dir: dir, Logf: func(string, ...any) {}}
	_, err := p.ts.Up(context.Background())
	check(err)

	// Ports 7000 to 7099 say hello and hang up. There are many of them because
	// netstack can't reuse a port pair for a minute.
	for port := 7000; port < 7100; port++ {
		p.serve(port, func(c net.Conn) { io.WriteString(c, "hello") })
	}
	p.serve(7, func(c net.Conn) { io.Copy(c, c) }) // echo

	ln, err := p.ts.Listen("tcp", ":80")
	check(err)
	go http.Serve(ln, http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/redirect" {
			http.Redirect(w, r, "/target", http.StatusFound)
			return
		}
		fmt.Fprintf(w, "%s %s", r.Method, r.URL.Path)
	}))
}

func (p *peer) serve(port int, handle func(net.Conn)) {
	ln, err := p.ts.Listen("tcp", fmt.Sprintf(":%d", port))
	check(err)
	go func() {
		for {
			c, err := ln.Accept()
			if err != nil {
				return
			}
			go func() {
				defer c.Close()
				handle(c)
			}()
		}
	}()
}

func (p *peer) handle(mux *http.ServeMux) {
	// Connects to addr, sends the request body and hangs up its side, or not if
	// open is set. Returns what comes back.
	mux.HandleFunc("/test/dial", func(w http.ResponseWriter, r *http.Request) {
		ctx, cancel := context.WithTimeout(r.Context(), 10*time.Second)
		defer cancel()
		c, err := p.ts.Dial(ctx, "tcp", r.URL.Query().Get("addr"))
		if err != nil {
			json.NewEncoder(w).Encode(map[string]string{"error": err.Error()})
			return
		}
		defer c.Close()
		io.Copy(c, r.Body)
		if r.URL.Query().Get("open") == "" {
			c.(interface{ CloseWrite() error }).CloseWrite()
		}
		c.SetReadDeadline(time.Now().Add(5 * time.Second))
		b, _ := io.ReadAll(c)
		json.NewEncoder(w).Encode(map[string]string{"data": string(b)})
	})
}

// ---- The relay -------------------------------------------------------------

// relay is a DERP server that can be switched off, which cuts every connection.
type relay struct {
	port    int
	ca      string // file with the certificate to trust
	cert    tls.Certificate
	handler http.Handler

	mu    sync.Mutex
	ln    net.Listener // or nil if it is off
	conns []net.Conn
}

func newRelay(dir string) *relay {
	k, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	check(err)
	tmpl := &x509.Certificate{
		SerialNumber: big.NewInt(1), Subject: pkix.Name{CommonName: "testnet"}, DNSNames: []string{"localhost"},
		NotBefore: time.Now().Add(-time.Hour), NotAfter: time.Now().Add(24 * time.Hour),
		IsCA: true, BasicConstraintsValid: true, KeyUsage: x509.KeyUsageCertSign | x509.KeyUsageDigitalSignature,
	}
	der, err := x509.CreateCertificate(rand.Reader, tmpl, tmpl, k.Public(), k)
	check(err)
	r := &relay{ca: filepath.Join(dir, "ca.pem"), cert: tls.Certificate{Certificate: [][]byte{der}, PrivateKey: k}}
	check(os.WriteFile(r.ca, pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: der}), 0o600))

	d := derpserver.New(key.NewNode(), func(string, ...any) {})
	mux := http.NewServeMux()
	mux.Handle("/derp", derpserver.AddWebSocketSupport(d, derpserver.Handler(d)))
	mux.HandleFunc("/derp/probe", derpserver.ProbeHandler)
	mux.HandleFunc("/derp/latency-check", derpserver.ProbeHandler)
	r.handler = mux
	return r
}

func (r *relay) start() {
	r.mu.Lock()
	defer r.mu.Unlock()
	if r.ln != nil {
		return
	}
	ln, err := net.Listen("tcp", fmt.Sprintf("127.0.0.1:%d", r.port))
	check(err)
	r.ln, r.port = ln, ln.Addr().(*net.TCPAddr).Port
	srv := &http.Server{
		Handler:   r.handler,
		TLSConfig: &tls.Config{Certificates: []tls.Certificate{r.cert}},
		ErrorLog:  log.New(io.Discard, "", 0),
		ConnState: func(c net.Conn, st http.ConnState) {
			if st == http.StateNew {
				r.mu.Lock()
				defer r.mu.Unlock()
				r.conns = append(r.conns, c)
			}
		},
		// DERP takes over the connection, which HTTP/2 doesn't allow.
		TLSNextProto: map[string]func(*http.Server, *tls.Conn, http.Handler){},
	}
	go srv.ServeTLS(ln, "", "")
}

func (r *relay) stop() {
	r.mu.Lock()
	defer r.mu.Unlock()
	if r.ln == nil {
		return
	}
	r.ln.Close()
	for _, c := range r.conns {
		c.Close()
	}
	r.ln, r.conns = nil, nil
}
