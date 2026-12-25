import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";

// Tauri loads the dev server on a fixed port and keeps its own console output visible.
export default defineConfig(({ command, mode }) => ({
  plugins: [react()],
  // The `?mock=1` sample data: in `vite dev` and the tests, and in a mock preview build (`npm run build:mock` or
  // `VITE_MOCK=1`). Any other build leaves it out, and a Tauri build (`TAURI_ENV_PLATFORM`) always does.
  define: { __MOCK__: JSON.stringify(command === "serve"
    || (!process.env.TAURI_ENV_PLATFORM && (mode === "mock" || process.env.VITE_MOCK === "1"))) },
  clearScreen: false,
  server: { port: 5173, strictPort: true },
  // Every asset as a file: the window's policy (tauri.conf.json) allows fonts from the app itself, not data: URLs.
  build: { target: "es2022", assetsInlineLimit: 0, rolldownOptions: { output: { codeSplitting: { groups: [
    { name: "icons", test: /[\\/]lucide-react[\\/]dist[\\/]esm[\\/]icons[\\/]/ },
  ] } } } },
  test: {
    environment: "happy-dom",
    include: ["src/**/*.test.jsx"],
  },
}));
