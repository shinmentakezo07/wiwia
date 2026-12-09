import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";
import tailwindcss from "@tailwindcss/vite";
import path from "node:path";

// Dev runs standalone at / (SPA routes live at the root); production builds
// with default base=/ so assets resolve at /assets/... and the FastAPI process
// serves the bundle from wiwi/server/static at the root.
export default defineConfig({
  plugins: [react(), tailwindcss()],
  resolve: {
    alias: { "@": path.resolve(__dirname, "src") },
  },
  build: {
    outDir: "../wiwi/server/static",
    emptyOutDir: true,
  },
  server: {
    allowedHosts: true,
    proxy: {
      "/admin": "http://localhost:4000",
      "/auth": "http://localhost:4000",
      "/public": "http://localhost:4000",
      // Playground chat is SSE: never buffer or time out the stream, or the
      // reply only appears (or never appears) after the whole turn finishes.
      "/v1": {
        target: "http://localhost:4000",
        changeOrigin: true,
        timeout: 0,
        proxyTimeout: 0,
        configure: (proxy) => {
          proxy.on("proxyReq", (req) => req.setHeader("Accept-Encoding", "identity"));
          proxy.on("proxyRes", (res) => {
            if (String(res.headers["content-type"] ?? "").includes("text/event-stream")) {
              res.headers["cache-control"] = "no-cache, no-transform";
              res.headers["x-accel-buffering"] = "no";
              res.socket?.setNoDelay(true);
            }
          });
        },
      },
      "/health": "http://localhost:4000",
    },
  },
});
