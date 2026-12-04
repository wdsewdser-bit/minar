import { defineConfig } from "vite";
import solidPlugin from "vite-plugin-solid";
import {execFileSync} from "node:child_process";
import {fileURLToPath} from "node:url";
import {readFileSync,writeFileSync} from "node:fs";
import {join} from "node:path";
import {gzipSync} from "node:zlib";
let commit="unknown";try{commit=execFileSync("git",["rev-parse","HEAD"],{cwd:fileURLToPath(new URL("..",import.meta.url)),encoding:"utf8"}).trim();if(execFileSync("git",["status","--porcelain","--untracked-files=no"],{cwd:fileURLToPath(new URL("..",import.meta.url)),encoding:"utf8"}).trim())commit+="-dirty";}catch{}

export default defineConfig({
  define:{__HARNESS_WEB_COMMIT__:JSON.stringify(commit)},
  plugins: [solidPlugin(),
    // 预压缩文本资源，服务端按 Accept-Encoding 直接返回 / Precompress text assets for the server to send as-is.
    {name:"harness-gzip",writeBundle(options,bundle){for(const file of Object.keys(bundle)){if(!/\.(js|css)$/.test(file))continue;const path=join(options.dir!,file);writeFileSync(path+".gz",gzipSync(readFileSync(path),{level:9}));}}},{name:"harness-build-marker",generateBundle(){this.emitFile({type:"asset",fileName:"build-info.json",source:JSON.stringify({web_commit:commit})});},transformIndexHtml(){return [{tag:"meta",attrs:{name:"harness-build",content:commit},injectTo:"head"}];}}],
  build: {
    target: "esnext",
    outDir: "dist",
    emptyOutDir: true
  },
  server: {
    proxy: {
      "/rpc": {
        target: "ws://127.0.0.1:8787",
        ws: true
      },
      "/auth": {
        target: "http://127.0.0.1:8787"
      },
      "/api": {
        target: "http://127.0.0.1:8787"
      },
      "/healthz": {
        target: "http://127.0.0.1:8787"
      }
    }
  }
});
