import { defineConfig } from "vite";
import solidPlugin from "vite-plugin-solid";

export default defineConfig({
  plugins: [solidPlugin()],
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
