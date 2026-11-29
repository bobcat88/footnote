// One list drives everything: <head> tags, JSON-LD, sitemap, llms.txt, the .md twins and the social cards.
// Bodies live in src/pages/<slug>.html; nav and footer in src/partials/.
export const GH = "https://gitlab.com/johanproust/footnote";
export const SUPPORT = "johan.velocity.lab@pm.me";
export const pages = [
  { slug: "index", path: "/", name: "Footnote One", mark: "n",
    title: "Footnote One · Local memory your coding agents can cite",
    description: "Footnote One gives your coding agent a local memory of your documents, your past work and your code. Install the Windows Setup app or prebuilt CLI binary; every answer says where it came from.",
    og: { title: "Footnote One: local memory your coding agents can cite", description: "Library for your documents, Memory for what your agent learns, Code for your codebase, Lean for smaller turns. Every answer shows its source.", alt: "Footnote One: your agent stops starting from zero.", card: ["Footnote One", "Your agent stops <em>starting from zero.</em>", "Local memory your coding agents can cite."] },
    line: "Install Footnote One (Windows Setup installer + prebuilt CLI binaries for Windows and Linux) and the tray Launcher." },
  { slug: "library", path: "/library", name: "Footnote Library", mark: "m-lib",
    title: "Footnote Library · Search your docs and notes, cited",
    description: "Search your notes, Office files, PDFs and the documentation of the libraries you use. Each result names the file, the line and whether the file changed since. Runs on your machine.",
    og: { title: "Footnote Library: search your docs and notes, cited", description: "Notes, Office files, PDFs and library docs, searched locally. Each result names the file, the line and whether it changed.", alt: "Footnote Library: search your notes, Office docs, PDFs and library docs. Each result names its source.", card: ["Footnote Library", "Search your docs and notes. <em>See the source.</em>", "File, line and freshness on every result."] },
    line: "Search notes, Office documents, PDFs and library docs; results carry file, line and freshness; measured quality and speed." },
  { slug: "memory", path: "/memory", name: "Footnote Memory", mark: "m-mem",
    title: "Footnote Memory · Your agent's memory, on your machine",
    description: "Your coding agent saves preferences, decisions and fixes in one file on your machine and gets relevant ones back via associative recall, shared hook + MCP dedup, branch cues and fix matching. See, edit and delete everything.",
    og: { title: "Footnote Memory: your agent's memory, on your machine", description: "Preferences, decisions and fixes, saved by your agent in one local file and recalled when they matter.", alt: "Footnote Memory: what your coding agent learns, kept in one file on your machine.", card: ["Footnote Memory", "What your agent learns <em>stays with you.</em>", "One local file. See it, edit it, delete it."] },
    line: "Agent memory in one local file; associative recall, error-fix & branch cues, pure-Rust encryption, how to inspect and delete it; recall results." },
  { slug: "code", path: "/code", name: "Footnote Code", mark: "m-code",
    title: "Footnote Code · Who calls what, without guessing",
    description: "Ask who calls a function, read bounded code via the graph, map external inputs and outputs, or inspect git-diff impact from the compiler's own index. Measured precision and token savings.",
    og: { title: "Footnote Code: who calls what, without guessing", description: "Callers, callees, bounded reads and I/O maps from the compiler's own index. It shows no caller rather than a wrong one.", alt: "Footnote Code: callers and callees from the compiler's own index.", card: ["Footnote Code", "Who calls this? <em>Not a guess.</em>", "Answers from the compiler's own index."] },
    line: "Callers and callees from the compiler's index, graph-first reads, git-diff impact radius, I/O map and architecture map; precision and recall by language." },
  { slug: "lean", path: "/lean", name: "Footnote Lean", mark: "m-lean",
    title: "Footnote Lean · Less noise and smaller turns for your agent",
    description: "Footnote Lean compacts noisy shell output while keeping every failure line, guards large and repeated reads in Antigravity, enforces one shared hook + MCP turn budget, and measures prefix cost.",
    og: { title: "Footnote Lean: noise goes, failures stay", description: "Shell compaction, read guards, shared hook + MCP budget and prefix audit on your machine. Measured receipts included.", alt: "Footnote Lean: shell noise goes, every failure line stays.", card: ["Footnote Lean", "Noise goes. <em>Failures stay.</em>", "Less for your agent to read, every turn."] },
    line: "Shell output filter that keeps failure lines, Antigravity read/re-read guards, unified hook + MCP budget, prefix audit, opt-in Lean B rules & benchmarks." },
];
