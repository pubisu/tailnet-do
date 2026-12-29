// Command testnet is a tailnet on localhost for the tests:
// Tailscale's test control server, a DERP relay and a Go device ("gopeer").
//
// It prints one line once it is up. Tests drive it over HTTP on 127.0.0.1:9913:
//
//	/get?addr=       GET http://addr/ from gopeer over the tailnet
//	/echo?addr=&n=   send n bytes to addr from gopeer and check that they come back
//	/node?name=      what control knows about a device
//	/logins?name=    the device's registrations since the last call
//	/minted?jwt=     the auth key that this OIDC token was traded for
//	/open?url=       open a login URL, as a person would
//	/approve?on=     turn device approval by an admin on or off
//	/forget?name=    remove a device, as control does to an ephemeral one
//	/outage?ms=&of=  take "control" or the "relay" down for a while
package main

import (
	"bytes"
	"context"
	"crypto/rand"
	"crypto/sha256"
	"crypto/tls"
	"encoding/json"
	"fmt"
	"io"
	"log"
	"net"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"strconv"
	"strings"
	"sync"
	"time"

	"tailscale.com/derp/derpserver"
	"tailscale.com/ipn/store/mem"
	"tailscale.com/tailcfg"
	"tailscale.com/tsnet"
	"tailscale.com/tstest/integration/testcontrol"
	"tailscale.com/types/key"
	"tailscale.com/types/logger"
)

const (
	controlAddr = "127.0.0.1:9911"
	derpAddr    = "127.0.0.1:9912"
	apiAddr     = "127.0.0.1:9913"
)

func must[T any](v T, err error) T {
	if err != nil {
		fmt.Fprintln(os.Stderr, "testnet:", err) // the log goes to gate
		os.Exit(1)
	}
	return v
}

// outlet is a listener that can be cut off. An HTTP server can't do that: it lets
// go of connections once they are upgraded, as all of Tailscale's are.
type outlet struct {
	net.Listener

	mu    sync.Mutex
	off   bool
	conns []net.Conn
}

func (o *outlet) Accept() (net.Conn, error) {
	for {
		c, err := o.Listener.Accept()
		if err != nil {
			return nil, err
		}
		o.mu.Lock()
		off := o.off
		if !off {
			o.conns = append(o.conns, c)
		}
		o.mu.Unlock()
		if !off {
			return c, nil
		}
		c.Close()
	}
}

// cut closes all connections and any new ones for the next d.
func (o *outlet) cut(d time.Duration) {
	o.mu.Lock()
	o.off = true
	for _, c := range o.conns {
		c.Close()
	}
	o.conns = nil
	o.mu.Unlock()
	time.Sleep(d)
	o.mu.Lock()
	o.off = false
	o.mu.Unlock()
}

// minted is what Tailscale's API was asked for to trade an OIDC token.
type minted struct {
	ClientID string          `json:"clientID"`
	Create   json.RawMessage `json:"create"`
}

// login is a registration that a device sent.
type login struct {
	AuthKey  string `json:"authKey"`
	Followup bool   `json:"followup"`
}

// gate gives the test control server the login rules of the real one. A device
// gets in with an auth key that starts with "tskey-", which works once, and after
// that without one. Any other has to open a login URL.
//
// The server has no hook for that, but it logs each request before it decides,
// so gate is its log output.
type gate struct {
	ctl *testcontrol.Server

	mu     sync.Mutex
	known  map[key.NodePublic]bool
	used   map[string]bool
	logins map[string][]login
}

func (g *gate) Write(line []byte) (int, error) {
	_, body, ok := bytes.Cut(line, []byte("Got *tailcfg.RegisterRequest: "))
	if !ok {
		_, body, ok = bytes.Cut(line, []byte("Got tailcfg.RegisterRequest: "))
	}
	if !ok {
		return len(line), nil
	}
	req := must(decode(body))
	var authKey string
	if req.Auth != nil {
		authKey = req.Auth.AuthKey
	}

	g.mu.Lock()
	defer g.mu.Unlock()
	if strings.HasPrefix(authKey, "tskey-") && !g.used[authKey] {
		g.used[authKey] = true
		g.known[req.NodeKey] = true
	}
	name := req.Hostinfo.Hostname
	g.logins[name] = append(g.logins[name], login{authKey, req.Followup != ""})
	g.ctl.RequireAuth = !g.known[req.NodeKey]
	return len(line), nil
}

func decode(b []byte) (req tailcfg.RegisterRequest, err error) {
	err = json.Unmarshal(b, &req)
	return req, err
}

func main() {
	log.SetFlags(0)
	quiet := logger.Discard

	derp := derpserver.New(key.NewNode(), quiet)
	relay := httptest.NewUnstartedServer(derpserver.AddWebSocketSupport(derp, derpserver.Handler(derp)))
	relay.Listener.Close()
	relayOutlet := &outlet{Listener: must(net.Listen("tcp", derpAddr))}
	relay.Listener = relayOutlet
	relay.Config.TLSNextProto = map[string]func(*http.Server, *tls.Conn, http.Handler){} // no HTTP/2
	relay.StartTLS()

	ctl := &testcontrol.Server{
		Logf:            quiet,
		Verbose:         true, // for gate
		ExplicitBaseURL: "http://" + controlAddr,
		MagicDNSDomain:  "test.ts.net",
		TagOwners:       map[string][]string{"tag:do": nil},
		DERPMap: &tailcfg.DERPMap{Regions: map[tailcfg.DERPRegionID]*tailcfg.DERPRegion{
			1: {RegionID: 1, RegionCode: "test", Nodes: []*tailcfg.DERPNode{{
				Name: "t1", RegionID: 1, HostName: "127.0.0.1", IPv4: "127.0.0.1", IPv6: "none",
				STUNPort: -1, DERPPort: 9912, InsecureForTests: true,
			}}},
		}},
	}
	g := &gate{ctl: ctl, known: map[key.NodePublic]bool{}, used: map[string]bool{}, logins: map[string][]login{}}
	controlOutlet := &outlet{Listener: must(net.Listen("tcp", controlAddr))}
	a := &api{minted: map[string]*minted{}}
	controlMux := http.NewServeMux()
	controlMux.Handle("/", ctl)
	controlMux.HandleFunc("POST /api/v2/oauth/token-exchange", a.exchange)
	controlMux.HandleFunc("POST /api/v2/tailnet/-/keys", a.createKey)
	go http.Serve(controlOutlet, controlMux)

	peer := &tsnet.Server{
		Dir: must(os.MkdirTemp("", "testnet")), Store: new(mem.Store), Ephemeral: true,
		Hostname: "gopeer", ControlURL: "http://" + controlAddr, AuthKey: "tskey-gopeer",
		Logf: quiet, UserLogf: quiet,
	}
	if os.Getenv("VERBOSE") != "" {
		peer.Logf = func(format string, args ...any) { fmt.Fprintf(os.Stderr, "gopeer: "+format+"\n", args...) }
	}
	defer os.RemoveAll(peer.Dir)
	log.SetOutput(g)
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	if _, err := peer.Up(ctx); err != nil {
		fmt.Fprintln(os.Stderr, "gopeer:", err)
		os.Exit(1)
	}
	ln := must(peer.Listen("tcp", ":80"))
	go http.Serve(ln, http.HandlerFunc(servePeer))

	node := func(name string) *tailcfg.Node {
		for _, n := range ctl.AllNodes() {
			if n.Hostinfo.Hostname() == name {
				return n
			}
		}
		return nil
	}

	mux := http.NewServeMux()
	handle := func(path string, f func(q url.Values) (any, error)) {
		mux.HandleFunc(path, func(w http.ResponseWriter, r *http.Request) {
			v, err := f(r.URL.Query())
			if err != nil {
				http.Error(w, err.Error(), http.StatusInternalServerError)
				return
			}
			json.NewEncoder(w).Encode(v)
		})
	}
	handle("/get", func(q url.Values) (any, error) {
		c := &http.Client{Timeout: 15 * time.Second, Transport: &http.Transport{DialContext: peer.Dial, DisableKeepAlives: true}}
		res, err := c.Get("http://" + q.Get("addr") + "/")
		if err != nil {
			return nil, err
		}
		defer res.Body.Close()
		body, err := io.ReadAll(res.Body)
		return string(body), err
	})
	handle("/echo", func(q url.Values) (any, error) {
		return echo(peer, q.Get("addr"), must(strconv.Atoi(q.Get("n"))))
	})
	handle("/node", func(q url.Values) (any, error) {
		n := node(q.Get("name"))
		if n == nil {
			return nil, fmt.Errorf("no such device")
		}
		return map[string]any{"addr": n.Addresses[0].Addr(), "tags": n.Tags}, nil
	})
	handle("/logins", func(q url.Values) (any, error) {
		g.mu.Lock()
		defer g.mu.Unlock()
		defer delete(g.logins, q.Get("name"))
		return g.logins[q.Get("name")], nil
	})
	handle("/minted", func(q url.Values) (any, error) {
		a.mu.Lock()
		defer a.mu.Unlock()
		return a.minted[q.Get("jwt")], nil
	})
	handle("/open", func(q url.Values) (any, error) {
		return ctl.CompleteAuth(q.Get("url")), nil
	})
	handle("/approve", func(q url.Values) (any, error) {
		ctl.RequireMachineAuth = q.Get("on") == "1"
		return true, nil
	})
	handle("/forget", func(q url.Values) (any, error) {
		n := node(q.Get("name"))
		if n == nil {
			return nil, fmt.Errorf("no such device")
		}
		g.mu.Lock()
		delete(g.known, n.Key)
		g.mu.Unlock()
		return true, nil
	})
	handle("/outage", func(q url.Values) (any, error) {
		ms := must(strconv.Atoi(q.Get("ms")))
		of := map[string]*outlet{"control": controlOutlet, "relay": relayOutlet}[q.Get("of")]
		of.cut(time.Duration(ms) * time.Millisecond)
		return true, nil
	})
	// A new device soon sees its network interface for the first time and drops
	// its relay connection for that. Let it, or it loses packets of the tests.
	time.Sleep(5 * time.Second)

	ln = must(net.Listen("tcp", apiAddr))
	fmt.Println("testnet is up")
	http.Serve(ln, mux)
}

// api has the parts of Tailscale's API that turn an OIDC token into an auth key.
type api struct {
	mu     sync.Mutex
	minted map[string]*minted // by OIDC token
}

func (a *api) exchange(w http.ResponseWriter, r *http.Request) {
	jwt := r.PostFormValue("jwt")
	switch jwt {
	case "refused-jwt":
		http.Error(w, "subject does not match", http.StatusForbidden)
		return
	case "moved-jwt":
		http.Redirect(w, r, "/elsewhere", http.StatusFound)
		return
	}
	a.mu.Lock()
	defer a.mu.Unlock()
	a.minted[jwt] = &minted{ClientID: r.PostFormValue("client_id")}
	json.NewEncoder(w).Encode(map[string]string{"access_token": "for " + jwt})
}

func (a *api) createKey(w http.ResponseWriter, r *http.Request) {
	jwt, _ := strings.CutPrefix(r.Header.Get("Authorization"), "Bearer for ")
	var req struct {
		Capabilities struct {
			Devices struct{ Create json.RawMessage }
		}
	}
	a.mu.Lock()
	defer a.mu.Unlock()
	m := a.minted[jwt]
	if err := json.NewDecoder(r.Body).Decode(&req); err != nil || m == nil {
		http.Error(w, "bad request", http.StatusBadRequest)
		return
	}
	m.Create = req.Capabilities.Devices.Create
	json.NewEncoder(w).Encode(map[string]string{"key": "tskey-minted-" + rand.Text()})
}

func servePeer(w http.ResponseWriter, r *http.Request) {
	switch r.URL.Path {
	case "/echo":
		w.Header().Set("X-Method", r.Method)
		w.Header().Set("X-Host", r.Host)
		w.Header().Set("X-Test", r.Header.Get("X-Test"))
		w.WriteHeader(http.StatusCreated)
		io.Copy(w, r.Body)
	default:
		fmt.Fprint(w, "hello from gopeer")
	}
}

// echo sends n random bytes, closes its side and checks what comes back.
func echo(peer *tsnet.Server, addr string, n int) (any, error) {
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	c, err := peer.Dial(ctx, "tcp", addr)
	if err != nil {
		return nil, err
	}
	defer c.Close()
	c.SetDeadline(time.Now().Add(30 * time.Second))
	sent := make([]byte, n)
	rand.Read(sent)
	go func() {
		c.Write(sent)
		c.(interface{ CloseWrite() error }).CloseWrite()
	}()
	h := sha256.New()
	got, err := io.Copy(h, c)
	if err != nil {
		return nil, fmt.Errorf("after %d bytes: %w", got, err)
	}
	if want := sha256.Sum256(sent); !bytes.Equal(h.Sum(nil), want[:]) {
		return nil, fmt.Errorf("sent %d bytes, got %d other bytes back", n, got)
	}
	return got, nil
}
