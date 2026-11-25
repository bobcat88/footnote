import "@fontsource/plus-jakarta-sans/600.css";
import "@fontsource/plus-jakarta-sans/700.css";
import "@fontsource/hanken-grotesk/400.css";
import "@fontsource/hanken-grotesk/500.css";
import "@fontsource/hanken-grotesk/600.css";
import "@fontsource/jetbrains-mono/400.css";
import "@fontsource/jetbrains-mono/500.css";
import "./styles.css";
import "./glass.css";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { createRoot } from "react-dom/client";
import App from "./App.jsx";
import { inApp } from "./data.js";
import Mini from "./Mini.jsx";
import Palette from "./Palette.jsx";
import { applySavedPalette } from "./ui.jsx";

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
createRoot(document.getElementById("root")).render(mini ? <Mini /> : palette ? <Palette /> : <App />);
