// 上游转发器：网关把改写好的请求交给它，它用 Go 标准库 net/http + crypto/tls 发往上游，
// 让 TLS ClientHello（JA3/JA4）与 agy（同为 Go 客户端）一致。只听 127.0.0.1。
// 请求：任意方法 http://127.0.0.1:<port><原路径>，头 X-Upstream-Host 指定上游主机（必须在白名单里），其余头原样转发。
// 响应：状态码、头、正文原样流式回传（SSE 逐块 Flush）。
package main

import (
	"crypto/tls"
	"flag"
	"log"
	"net/http"
	"os"
	"time"
)

var allowed = map[string]bool{"daily-cloudcode-pa.googleapis.com": true, "cloudcode-pa.googleapis.com": true}

func main() {
	addr := flag.String("listen", "127.0.0.1:18878", "listen address")
	flag.Parse()
	// 和 agy 一样只协商 http/1.1。代理按环境变量（正常运行不设，测试指纹时指向记录代理）。
	var protos http.Protocols
	protos.SetHTTP1(true)
	tr := &http.Transport{
		Proxy:               http.ProxyFromEnvironment,
		TLSClientConfig:     &tls.Config{NextProtos: []string{"http/1.1"}}, // agy 的 ClientHello 带 ALPN http/1.1
		Protocols:           &protos,
		MaxIdleConnsPerHost: 8,
		IdleConnTimeout:     90 * time.Second,
		TLSHandshakeTimeout: 15 * time.Second,
		DisableCompression:  true, // Accept-Encoding 由调用方原样带（agy 发 gzip），不自动解压
	}
	client := &http.Client{Transport: tr}
	h := func(w http.ResponseWriter, r *http.Request) {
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
		for k, vs := range r.Header {
			switch http.CanonicalHeaderKey(k) {
			case "X-Upstream-Host", "Connection", "Proxy-Connection", "Keep-Alive", "Transfer-Encoding", "Te", "Trailer", "Upgrade", "Host":
				continue
			}
			for _, v := range vs {
				req.Header.Add(k, v)
			}
		}
		req.ContentLength = r.ContentLength
		resp, err := client.Do(req)
		if err != nil {
			http.Error(w, "upstream: "+err.Error(), http.StatusBadGateway)
			return
		}
		defer resp.Body.Close()
		for k, vs := range resp.Header {
			for _, v := range vs {
				w.Header().Add(k, v)
			}
		}
		w.WriteHeader(resp.StatusCode)
		fl, _ := w.(http.Flusher)
		buf := make([]byte, 16*1024)
		for {
			n, err := resp.Body.Read(buf)
			if n > 0 {
				if _, werr := w.Write(buf[:n]); werr != nil {
					return
				}
				if fl != nil {
					fl.Flush()
				}
			}
			if err != nil {
				return
			}
		}
	}
	srv := &http.Server{Addr: *addr, Handler: http.HandlerFunc(h)}
	log.SetOutput(os.Stderr)
	log.Printf("upstream forwarder listening on %s", *addr)
	log.Fatal(srv.ListenAndServe())
}
