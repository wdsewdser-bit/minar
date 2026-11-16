import { defineConfig } from "vite";
import solidPlugin from "vite-plugin-solid";
import {execFileSync} from "node:child_process";
import {fileURLToPath} from "node:url";
let commit="unknown";try{commit=execFileSync("git",["rev-parse","HEAD"],{cwd:fileURLToPath(new URL("..",import.meta.url)),encoding:"utf8"}).trim();if(execFileSync("git",["status","--porcelain","--untracked-files=no"],{cwd:fileURLToPath(new URL("..",import.meta.url)),encoding:"utf8"}).trim())commit+="-dirty";}catch{}

export default defineConfig({
  define:{__HARNESS_WEB_COMMIT__:JSON.stringify(commit)},
  plugins: [solidPlugin(),{name:"harness-build-marker",generateBundle(){this.emitFile({type:"asset",fileName:"build-info.json",source:JSON.stringify({web_commit:commit})});},transformIndexHtml(){return [{tag:"meta",attrs:{name:"harness-build",content:commit},injectTo:"head"}];}}],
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
      "/healthz": {
        target: "http://127.0.0.1:8787"
      }
    }
  }
});
