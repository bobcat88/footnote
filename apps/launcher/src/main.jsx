import "./fonts.css";
import "./tokens.css";
import "./styles.css";
import "./glass.css";
import "./glass-screens.css";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { Suspense, lazy } from "react";
import { createRoot } from "react-dom/client";
import { inApp } from "./data.js";
import ErrorBoundary from "./ErrorBoundary.jsx";
import { applySavedPalette } from "./ui.jsx";

const App = lazy(() => import("./App.jsx"));
const Mini = lazy(() => import("./Mini.jsx"));
const Palette = lazy(() => import("./Palette.jsx"));

applySavedPalette();
// One palette for all windows: a choice made in one reaches the others through storage.
addEventListener("storage", (e) => e.key === "footnote.palette" && applySavedPalette());

// One page, three windows: `mini` and `palette` show their dedicated compact views; in a browser, `#/mini` and `#/palette` do.
const winLabel = inApp ? getCurrentWindow().label : null;
const mini = winLabel ? winLabel === "mini" : location.hash.startsWith("#/mini");
const palette = winLabel ? winLabel === "palette" : location.hash.startsWith("#/palette");
// Opaque frameless windows draw their own palette background and border instead of OS chrome.
document.documentElement.classList.toggle("mini-win", mini);
document.documentElement.classList.toggle("palette-win", palette);
document.documentElement.classList.toggle("palette-browser", palette && !inApp);
createRoot(document.getElementById("root")).render(
  <ErrorBoundary>
    <Suspense fallback={null}>
      {mini ? <Mini /> : palette ? <Palette /> : <App />}
    </Suspense>
  </ErrorBoundary>,
);
