package main

import (
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"time"
	"testing"
)

type roundTripFunc func(*http.Request) (*http.Response, error)

func (f roundTripFunc) RoundTrip(r *http.Request) (*http.Response, error) {
	return f(r)
}

func TestCopyFilteredHeadersStripsHopByHopAndConnectionTokens(t *testing.T) {
	src := http.Header{
		"Content-Type":        {"application/json"},
		"Authorization":       {"Bearer secret"},
		"X-Custom-Keep":       {"yes"},
		"Connection":          {"keep-alive, X-Custom-Hop, x-other-hop"},
		"Keep-Alive":          {"timeout=5"},
		"Proxy-Authenticate":  {"Basic"},
		"Proxy-Authorization": {"Basic abc"},
		"Proxy-Connection":    {"keep-alive"},
		"Te":                  {"trailers"},
		"Trailer":             {"X-Trailer"},
		"Trailers":            {"X-Trailers"},
		"Transfer-Encoding":   {"chunked"},
		"Upgrade":             {"h2c"},
		"X-Custom-Hop":        {"strip-me"},
		"X-Other-Hop":         {"strip-me-too"},
		"X-Upstream-Host":     {"cloudcode-pa.googleapis.com"},
		"Host":                {"127.0.0.1:18878"},
	}
	dst := make(http.Header)
	copyFilteredHeaders(dst, src, "X-Upstream-Host", "Host")

	wantKept := map[string]string{
		"Content-Type":  "application/json",
		"Authorization": "Bearer secret",
		"X-Custom-Keep": "yes",
	}
	for k, want := range wantKept {
		if got := dst.Get(k); got != want {
			t.Errorf("header %q = %q, want %q", k, got, want)
		}
	}

	wantStripped := []string{
		"Connection",
		"Keep-Alive",
		"Proxy-Authenticate",
		"Proxy-Authorization",
		"Proxy-Connection",
		"Te",
		"Trailer",
		"Trailers",
		"Transfer-Encoding",
		"Upgrade",
		"X-Custom-Hop",
		"X-Other-Hop",
		"X-Upstream-Host",
		"Host",
	}
	for _, k := range wantStripped {
		if got := dst.Get(k); got != "" {
			t.Errorf("hop-by-hop header %q was not stripped: %q", k, got)
		}
	}
}

func TestHandlerStripsHopByHopHeadersOnRequestAndResponse(t *testing.T) {
	var seenReqHeader http.Header
	client := &http.Client{
		Transport: roundTripFunc(func(req *http.Request) (*http.Response, error) {
			seenReqHeader = req.Header.Clone()
			return &http.Response{
				StatusCode: http.StatusOK,
				Header: http.Header{
					"Content-Type":        {"text/event-stream"},
					"X-Resp-Keep":         {"ok"},
					"Connection":          {"X-Resp-Hop, Keep-Alive"},
					"Keep-Alive":          {"timeout=10"},
					"Proxy-Authenticate":  {"Negotiate"},
					"Proxy-Authorization": {"Basic xyz"},
					"Te":                  {"trailers"},
					"Trailer":             {"Expires"},
					"Trailers":            {"Expires"},
					"Transfer-Encoding":   {"chunked"},
					"Upgrade":             {"websocket"},
					"X-Resp-Hop":          {"gone"},
				},
				Body: io.NopCloser(strings.NewReader("data: {}\n\n")),
			}, nil
		}),
	}

	req := httptest.NewRequest(http.MethodPost, "/v1internal:streamGenerateContent", strings.NewReader("{}"))
	req.Header.Set("X-Upstream-Host", "cloudcode-pa.googleapis.com")
	req.Header.Set("X-Req-Keep", "keep")
	req.Header.Set("Connection", "X-Req-Hop")
	req.Header.Set("X-Req-Hop", "drop")
	req.Header.Set("Proxy-Authorization", "Basic secret")
	req.Header.Set("Upgrade", "h2c")

	rec := httptest.NewRecorder()
	newHandler(client).ServeHTTP(rec, req)

	if rec.Code != http.StatusOK {
		t.Fatalf("status = %d, want 200", rec.Code)
	}
	if seenReqHeader.Get("X-Req-Keep") != "keep" {
		t.Errorf("X-Req-Keep not forwarded")
	}
	for _, h := range []string{"Connection", "X-Req-Hop", "Proxy-Authorization", "Upgrade", "X-Upstream-Host"} {
		if got := seenReqHeader.Get(h); got != "" {
			t.Errorf("request header %q was not stripped: %q", h, got)
		}
	}
	if rec.Header().Get("X-Resp-Keep") != "ok" {
		t.Errorf("X-Resp-Keep not forwarded")
	}
	for _, h := range []string{"Connection", "Keep-Alive", "Proxy-Authenticate", "Proxy-Authorization", "Te", "Trailer", "Trailers", "Transfer-Encoding", "Upgrade", "X-Resp-Hop"} {
		if got := rec.Header().Get(h); got != "" {
			t.Errorf("response header %q was not stripped: %q", h, got)
		}
	}
}

func TestTimeoutsConfigured(t *testing.T) {
	tr := newTransport()
	if tr.ResponseHeaderTimeout < 300*time.Second {
		t.Errorf("Transport.ResponseHeaderTimeout = %v, want >= 300s", tr.ResponseHeaderTimeout)
	}
	srv := newServer("127.0.0.1:0", http.NotFoundHandler())
	if srv.ReadHeaderTimeout <= 0 {
		t.Errorf("Server.ReadHeaderTimeout = %v, want > 0", srv.ReadHeaderTimeout)
	}
}


type failingBody struct {
	chunks [][]byte
	err    error
}

func (f *failingBody) Read(p []byte) (int, error) {
	if len(f.chunks) > 0 {
		n := copy(p, f.chunks[0])
		f.chunks[0] = f.chunks[0][n:]
		if len(f.chunks[0]) == 0 {
			f.chunks = f.chunks[1:]
		}
		return n, nil
	}
	return 0, f.err
}

func (f *failingBody) Close() error { return nil }

func TestTransportKeepAliveAndIdleTimeout(t *testing.T) {
	tr := newTransport()
	if tr.DialContext == nil {
		t.Fatalf("expected DialContext with TCP KeepAlive configured")
	}
	if tr.IdleConnTimeout != 30*time.Second {
		t.Fatalf("expected IdleConnTimeout=30s, got %v", tr.IdleConnTimeout)
	}
	if tr.ResponseHeaderTimeout != 300*time.Second {
		t.Fatalf("expected ResponseHeaderTimeout=300s, got %v", tr.ResponseHeaderTimeout)
	}
}

func TestHandlerAbortsDownstreamOnMidStreamReadError(t *testing.T) {
	client := &http.Client{
		Transport: roundTripFunc(func(req *http.Request) (*http.Response, error) {
			return &http.Response{
				StatusCode: http.StatusOK,
				Header:     http.Header{"Content-Type": []string{"text/event-stream"}},
				Body: &failingBody{
					chunks: [][]byte{[]byte(`data: {"partial":true}` + "\n\n")},
					err:    io.ErrUnexpectedEOF,
				},
			}, nil
		}),
	}
	srv := httptest.NewServer(newHandler(client))
	defer srv.Close()

	req, err := http.NewRequest(http.MethodPost, srv.URL+"/v1internal:streamGenerateContent?alt=sse", nil)
	if err != nil {
		t.Fatal(err)
	}
	req.Header.Set("X-Upstream-Host", "daily-cloudcode-pa.googleapis.com")
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	defer resp.Body.Close()

	_, readErr := io.ReadAll(resp.Body)
	if readErr == nil {
		t.Fatalf("expected downstream read error when upstream drops mid-stream, got clean EOF")
	}
}
