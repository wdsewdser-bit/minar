// The forwarder: it sends the requests that the gateway prepared, with net/http and crypto/tls of Go. agy is a Go
// program too, so the TLS ClientHello (JA3/JA4) is the same. It listens on 127.0.0.1 only.
// Request: any method, http://127.0.0.1:<port><path>. The header X-Upstream-Host names the host, which has to be in the
// list of allowed hosts; the other headers go on unchanged.
// Response: status, headers and body come back as they are, each piece at once (SSE).
package main

import (
	"crypto/tls"
	"errors"
	"flag"
	"io"
	"log"
	"net"
	"net/http"
	"os"
	"strings"
	"time"
)

var allowed = map[string]bool{
	"daily-cloudcode-pa.googleapis.com": true,
	"cloudcode-pa.googleapis.com":       true,
}

var hopByHopHeaders = map[string]bool{
	"Connection":          true,
	"Keep-Alive":          true,
	"Proxy-Authenticate":  true,
	"Proxy-Authorization": true,
	"Proxy-Connection":    true,
	"Te":                  true,
	"Trailer":             true,
	"Trailers":            true,
	"Transfer-Encoding":   true,
	"Upgrade":             true,
}

// copyFilteredHeaders copies headers from src to dst while stripping RFC 7230/9110
// hop-by-hop headers, any header names listed in Connection, and any extraSkip keys.
func copyFilteredHeaders(dst, src http.Header, extraSkip ...string) {
	skip := make(map[string]bool, len(extraSkip)+4)
	for _, k := range extraSkip {
		skip[http.CanonicalHeaderKey(k)] = true
	}
	for _, connVal := range src.Values("Connection") {
		for _, field := range strings.Split(connVal, ",") {
			if name := strings.TrimSpace(field); name != "" {
				skip[http.CanonicalHeaderKey(name)] = true
			}
		}
	}
	for k, vs := range src {
		ck := http.CanonicalHeaderKey(k)
		if hopByHopHeaders[ck] || skip[ck] {
			continue
		}
		for _, v := range vs {
			dst.Add(k, v)
		}
	}
}

func newTransport() *http.Transport {
	// Only http/1.1, like agy. The proxy comes from the environment: normally there is none, and a test of the fingerprint
	// sets one that records.
	var protos http.Protocols
	protos.SetHTTP1(true)
	dialer := &net.Dialer{
		Timeout:   30 * time.Second,
		KeepAlive: 15 * time.Second,
	}
	return &http.Transport{
		Proxy:                 http.ProxyFromEnvironment,
		DialContext:           dialer.DialContext,
		TLSClientConfig:       &tls.Config{NextProtos: []string{"http/1.1"}}, // agy sends ALPN http/1.1
		Protocols:             &protos,
		MaxIdleConnsPerHost:   8,
		IdleConnTimeout:       15 * time.Second,
		TLSHandshakeTimeout:   15 * time.Second,
		ResponseHeaderTimeout: 300 * time.Second,
		DisableCompression:    true, // The caller sends its own Accept-Encoding (agy: gzip) and unpacks the answer.
	}
}

func newHandler(client *http.Client) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		host := r.Header.Get("X-Upstream-Host")
		if !allowed[host] {
			http.Error(w, "upstream host not allowed", http.StatusForbidden)
			return
		}
		req, err := http.NewRequestWithContext(r.Context(), r.Method, "https://"+host+r.URL.RequestURI(), r.Body)
		if err != nil {
			http.Error(w, err.Error(), http.StatusBadRequest)
			return
		}
		copyFilteredHeaders(req.Header, r.Header, "X-Upstream-Host", "Host")
		req.ContentLength = r.ContentLength
		started := time.Now()
		resp, err := client.Do(req)
		if err != nil {
			if r.Context().Err() == nil {
				log.Printf("upstream request error after %s (%s %s): %v", time.Since(started).Round(time.Millisecond), r.Method, r.URL.Path, err)
			}
			http.Error(w, "upstream: "+err.Error(), http.StatusBadGateway)
			return
		}
		defer resp.Body.Close()
		copyFilteredHeaders(w.Header(), resp.Header)
		w.WriteHeader(resp.StatusCode)
		fl, _ := w.(http.Flusher)
		buf := make([]byte, 16*1024)
		var totalWritten int64
		for {
			n, err := resp.Body.Read(buf)
			if n > 0 {
				if _, werr := w.Write(buf[:n]); werr != nil {
					return
				}
				totalWritten += int64(n)
				if fl != nil {
					fl.Flush()
				}
			}
			if err != nil {
				if !errors.Is(err, io.EOF) && r.Context().Err() == nil {
					log.Printf("upstream stream read error after %d bytes (%s %s): %v", totalWritten, r.Method, r.URL.Path, err)
					panic(http.ErrAbortHandler)
				}
				return
			}
		}
	})
}

func newServer(addr string, handler http.Handler) *http.Server {
	return &http.Server{
		Addr:              addr,
		Handler:           handler,
		ReadHeaderTimeout: 30 * time.Second,
	}
}

func main() {
	addr := flag.String("listen", "127.0.0.1:18878", "listen address")
	flag.Parse()
	client := &http.Client{Transport: newTransport()}
	srv := newServer(*addr, newHandler(client))
	log.SetOutput(os.Stderr)
	log.Printf("upstream forwarder listening on %s", *addr)
	log.Fatal(srv.ListenAndServe())
}
