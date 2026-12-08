import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";
import tailwindcss from "@tailwindcss/vite";
import fs from "node:fs";
import path from "path";

function readEnvValue(filePath: string, key: string): string | undefined {
  if (!fs.existsSync(filePath)) return undefined;
  const keyPattern = new RegExp(`^\\s*(?:export\\s+)?${key}\\s*=\\s*(.*?)\\s*$`, "m");
  const match = fs.readFileSync(filePath, "utf8").match(keyPattern);
  if (!match) return undefined;

  const value = match[1].trim();
  if (value.startsWith('"') || value.startsWith("'")) {
    const end = value.lastIndexOf(value[0]);
    if (end > 0 && (!value.slice(end + 1).trim() || value.slice(end + 1).trim().startsWith("#"))) {
      return value.slice(1, end);
    }
  }
  return value.replace(/\s+#.*$/, "").trim();
}

export default defineConfig(() => {
  const backendDir = path.resolve(__dirname, "../backend");
  const backendPort = readEnvValue(path.join(backendDir, ".env"), "PORT");
  const rootPort = backendPort === undefined
    ? readEnvValue(path.resolve(backendDir, "../.env"), "PORT")
    : undefined;
  const configuredPort = process.env.PORT || backendPort || rootPort;
  const backendTarget = `http://localhost:${Number(configuredPort) || 3001}`;

  return {
    plugins: [tailwindcss(), react()],
    define: {
      "process.env": {},
    },
    resolve: {
      alias: {
        "@": path.resolve(__dirname, "./src"),
      },
    },
    server: {
      port: 5177,
      strictPort: true,
      allowedHosts: true,
      proxy: {
        // All /api/* → backend
        "/api": {
          target: backendTarget,
          changeOrigin: true,
          secure: false,
        },
        // LLM proxy endpoints → backend
        "/v1": {
          target: backendTarget,
          changeOrigin: true,
          secure: false,
        },
        "/v1beta": {
          target: backendTarget,
          changeOrigin: true,
          secure: false,
        },
      },
    },
    build: {
      outDir: "dist",
      manifest: true,
      rollupOptions: {
        output: {
          entryFileNames: "assets/[name].[hash].js",
          chunkFileNames: "assets/[name].[hash].js",
          assetFileNames: "assets/[name].[hash][extname]",
          // Split vendor chunks for better caching. Heavy, rarely-used libraries
          // are isolated so routes that don't touch them never download them.
          manualChunks: {
            react: ["react", "react-dom"],
            router: ["react-router-dom"],
            zustand: ["zustand"],
            charts: ["recharts"],
            flow: ["@xyflow/react"],
            editor: ["@monaco-editor/react", "monaco-editor"],
            markdown: ["marked"],
            dnd: [
              "@dnd-kit/core",
              "@dnd-kit/sortable",
              "@dnd-kit/modifiers",
              "@dnd-kit/utilities",
            ],
          },
        },
      },
    },
  };
});
