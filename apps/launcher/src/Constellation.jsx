import { useMemo, useState } from "react";
import { KIND, NS, clipLabel } from "./CodeMap.jsx";
import { constellationNeighbors } from "./codeMap/coolView.js";
import { num } from "./data.js";

export function Constellation({ constellation, edges, sel, setSel, go, coolVp, reducedMotion }) {
  const [hoveredId, setHoveredId] = useState(null);
  const activeFocusId = hoveredId ?? sel;
  const constellationFocus = useMemo(() => constellationNeighbors(edges, activeFocusId), [edges, activeFocusId]);
  return (
            <svg
              xmlns={NS}
              className={`cmap-constellation${reducedMotion ? " is-static" : ""}`}
              data-reduced-motion={reducedMotion ? "true" : "false"}
              aria-label="Whole-graph constellation view"
            >
              <g ref={coolVp}>
                <g className="cm-c-edges">
                  {constellation.edges.map((edge) => {
                    const hot = constellationFocus?.incidentEdgeIndices.has(edge.idx);
                    const dim = Boolean(activeFocusId && !hot);
                    const cls = `cm-c-edge ${edge.kind}${hot ? " is-hot" : ""}${dim ? " is-dim" : ""}`;
                    return (
                      <path
                        key={`ce-${edge.idx}`}
                        d={edge.d}
                        className={cls}
                        strokeWidth={edge.strokeWidth}
                      />
                    );
                  })}
                </g>
                <g className="cm-c-nodes">
                  {constellation.nodes.map((n) => {
                    const isSel = n.id === sel;
                    const isHover = n.id === hoveredId;
                    const isNeighbor = Boolean(constellationFocus?.neighbors.has(n.id));
                    const isDim = Boolean(activeFocusId && n.id !== activeFocusId && !isNeighbor);
                    const cls = `cm-c-node k-${n.node.kind}${isSel ? " is-sel" : ""}${isHover ? " is-hover" : ""}${isNeighbor ? " is-neighbor" : ""}${isDim ? " is-dim" : ""}`;
                    const orbStyle = {
                      "--node-acc": n.accent,
                      "--drift-x": n.drift.ax,
                      "--drift-y": n.drift.ay,
                      "--drift-dur": `${n.drift.duration}s`,
                      "--drift-delay": `-${n.drift.phase}s`,
                    };
                    return (
                      <g
                        key={n.id}
                        className={cls}
                        data-id={n.id}
                        transform={`translate(${n.x},${n.y})`}
                        tabIndex={0}
                        role="button"
                        aria-pressed={isSel}
                        aria-label={`${n.node.title}${n.node.kind ? `, ${KIND[n.node.kind]}` : ""}`}
                        onMouseEnter={() => setHoveredId(n.id)}
                        onMouseLeave={() => setHoveredId((prev) => (prev === n.id ? null : prev))}
                        onClick={(ev) => {
                          ev.stopPropagation();
                          setSel(n.id);
                        }}
                        onDoubleClick={(ev) => {
                          ev.stopPropagation();
                          if (n.node.drill) go(n.node.drill);
                        }}
                        onKeyDown={(ev) => {
                          if (ev.key !== "Enter" && ev.key !== " ") return;
                          ev.preventDefault();
                          ev.stopPropagation();
                          if (sel === n.id && n.node.drill && ev.key === "Enter") go(n.node.drill);
                          else setSel(n.id);
                        }}
                      >
                        <g className="cm-c-orb" style={orbStyle}>
                          <circle className="cm-c-halo" r={n.r + 7} />
                          <circle className="cm-c-core" r={n.r} />
                          <text className="cm-c-label" y={n.r + 14} textAnchor="middle">
                            {clipLabel(n.node.title, 22)}
                          </text>
                        </g>
                      </g>
                    );
                  })}
                </g>
              </g>
            </svg>
  );
}

export default Constellation;
