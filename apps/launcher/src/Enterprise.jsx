import "./enterprise.css";
import { useEffect, useRef, useState } from "react";

// Planned Footnote Enterprise modules (separate private commercial repository).
// Footnote One stays free and complete; Enterprise adds directory identity, rights, federation, and governance.
export const ENTERPRISE_PRODUCTS = [
  {
    id: "alias",
    name: "Alias",
    tagline: "Pseudonymisation before text reaches any model",
    summary:
      "Replaces names, account identifiers and personal details before prompts leave the machine, then restores them in the answer with zero retention.",
    features: [
      "Live redaction and restoration for cloud and local models",
      "Educational GDPR notices customisable by HR or the DPO",
      "Team-level catch trends to measure learning, never per-person tracking",
    ],
    color: "var(--c1)",
    tilt: -4,
    offsetY: 6,
    Mark: () => (
      <svg viewBox="0 0 28 28" width="24" height="24" fill="none" stroke="currentColor" strokeWidth="1.75" strokeLinecap="round" strokeLinejoin="round">
        <path d="M14 3.5l8 3.2v6.6c0 5.1-3.4 9.2-8 11.2-4.6-2-8-6.1-8-11.2V6.7l8-3.2z" />
        <path d="M9.8 13.5h8.4" />
        <path d="M11.2 10l-1.8 1.8 1.8 1.7" />
        <path d="M16.8 17l1.8-1.7-1.8-1.8" />
      </svg>
    ),
  },
  {
    id: "sso-rights",
    name: "Sign-on & Rights",
    tagline: "Corporate identity, access control and key custody",
    summary:
      "Connects the engine to your company directory so agents can only read the projects and compartments the signed-in person may access.",
    features: [
      "Single sign-on sessions with instant forced revocation",
      "Directory-backed project rights and sensitivity compartments",
      "Company-managed encryption keys and audited key recovery",
    ],
    color: "var(--c2)",
    tilt: 3,
    offsetY: -6,
    Mark: () => (
      <svg viewBox="0 0 28 28" width="24" height="24" fill="none" stroke="currentColor" strokeWidth="1.75" strokeLinecap="round" strokeLinejoin="round">
        <circle cx="10.5" cy="11.5" r="4" />
        <path d="M14 13.8l9.5 0M20 13.8v3.2M23 13.8v2.2" />
        <path d="M5.5 22c0-2.6 2.2-4.5 5-4.5s5 1.9 5 4.5" />
      </svg>
    ),
  },
  {
    id: "federation",
    name: "Federation",
    tagline: "One router across team, unit and company indexes",
    summary:
      "Queries self-contained team indexes in parallel, enforcing access control before ranking and merging answers into one cited result.",
    features: [
      "Rights-filtered routing across department and company libraries",
      "Governed promotion from personal or team notes to shared indexes",
      "Same storage and citation format as Footnote One — no fork",
    ],
    color: "var(--acc2)",
    tilt: -2.5,
    offsetY: 4,
    Mark: () => (
      <svg viewBox="0 0 28 28" width="24" height="24" fill="none" stroke="currentColor" strokeWidth="1.75" strokeLinecap="round" strokeLinejoin="round">
        <circle cx="14" cy="14" r="3" />
        <circle cx="6.5" cy="7.5" r="2.2" />
        <circle cx="21.5" cy="7.5" r="2.2" />
        <circle cx="6.5" cy="20.5" r="2.2" />
        <circle cx="21.5" cy="20.5" r="2.2" />
        <path d="M8.3 9.1l3.6 3.1M19.7 9.1l-3.6 3.1M8.3 18.9l3.6-3.1M19.7 18.9l-3.6-3.1" />
      </svg>
    ),
  },
  {
    id: "portfolio",
    name: "Portfolio",
    tagline: "Cross-project architecture and department roll-ups",
    summary:
      "Unifies every repository, code graph and usage metric across teams into one role-scoped overview for engineering leadership.",
    features: [
      "Cross-repository dependency views across teams and units",
      "Aggregated token usage and Lean savings roll-ups by department",
      "Scoped by company rights without exposing individual activity",
    ],
    color: "var(--c4)",
    tilt: 3.5,
    offsetY: -5,
    Mark: () => (
      <svg viewBox="0 0 28 28" width="24" height="24" fill="none" stroke="currentColor" strokeWidth="1.75" strokeLinecap="round" strokeLinejoin="round">
        <rect x="4.5" y="5" width="8" height="8" rx="2.2" />
        <rect x="15.5" y="5" width="8" height="8" rx="2.2" />
        <rect x="4.5" y="16" width="8" height="7" rx="2.2" />
        <path d="M16 21.5v-3M19.5 21.5v-5M23 21.5v-2" />
      </svg>
    ),
  },
  {
    id: "curated-skills",
    name: "Curated Skills",
    tagline: "Governed company playbooks and mandatory glossaries",
    summary:
      "Ships vetted role skills, internal terminology and machine-wide policies so every coding agent follows your organisation's standards.",
    features: [
      "Role-tailored skill packs and company-wide glossaries",
      "Policy-locked controls enforced via machine-level configuration",
      "Auditable revisions with team review before rollout",
    ],
    color: "var(--acc)",
    tilt: -3,
    offsetY: 5,
    Mark: () => (
      <svg viewBox="0 0 28 28" width="24" height="24" fill="none" stroke="currentColor" strokeWidth="1.75" strokeLinecap="round" strokeLinejoin="round">
        <rect x="5" y="4.5" width="18" height="19" rx="3" />
        <path d="M9.5 10.5l1.6 1.6 3.2-3.2M9.5 17l1.6 1.6 3.2-3.2" />
        <path d="M16.5 11.5h3M16.5 17.5h3" />
      </svg>
    ),
  },
  {
    id: "compliance-kit",
    name: "Compliance Kit",
    tagline: "Ready-made validation packs for regulated deployments",
    summary:
      "Bundles the records, data-flow diagrams and central audit exports needed for DPO, security, AI Act and works-council reviews.",
    features: [
      "Pre-built dossiers for DPO, IT security, AI Act and works councils",
      "Central audit log export and hash-checked data-flow records",
      "Commercial-licence-clean model and dependency inventory",
    ],
    color: "var(--ok)",
    tilt: 2.5,
    offsetY: -4,
    Mark: () => (
      <svg viewBox="0 0 28 28" width="24" height="24" fill="none" stroke="currentColor" strokeWidth="1.75" strokeLinecap="round" strokeLinejoin="round">
        <path d="M7.5 4.5h9.2l4.8 4.8v14.2a1.5 1.5 0 0 1-1.5 1.5H7.5A1.5 1.5 0 0 1 6 23.5V6a1.5 1.5 0 0 1 1.5-1.5z" />
        <path d="M16.5 4.5V9.5h5" />
        <path d="M10.2 16.5l2.5 2.5 5.1-5.1" />
      </svg>
    ),
  },
];

export default function Enterprise() {
  const [index, setIndex] = useState(0);
  const [pinned, setPinned] = useState(false);
  const [hovering, setHovering] = useState(false);
  const [reducedMotion, setReducedMotion] = useState(() =>
    typeof matchMedia !== "undefined" && matchMedia("(prefers-reduced-motion: reduce)").matches,
  );
  const [hidden, setHidden] = useState(() => (typeof document !== "undefined" ? Boolean(document.hidden) : false));
  const [blurred, setBlurred] = useState(false);
  const tabRefs = useRef([]);

  useEffect(() => {
    if (typeof matchMedia === "undefined") return;
    const mq = matchMedia("(prefers-reduced-motion: reduce)");
    const onChange = () => setReducedMotion(mq.matches);
    mq.addEventListener("change", onChange);
    return () => mq.removeEventListener("change", onChange);
  }, []);

  useEffect(() => {
    if (typeof document === "undefined") return;
    const onVisibility = () => {
      const isHidden = Boolean(document.hidden);
      setHidden(isHidden);
    };
    document.addEventListener("visibilitychange", onVisibility);
    return () => document.removeEventListener("visibilitychange", onVisibility);
  }, []);

  useEffect(() => {
    if (typeof window === "undefined") return;
    const onBlur = () => setBlurred(true);
    const onFocus = () => setBlurred(false);
    window.addEventListener("blur", onBlur);
    window.addEventListener("focus", onFocus);
    return () => {
      window.removeEventListener("blur", onBlur);
      window.removeEventListener("focus", onFocus);
    };
  }, []);

  const current = ENTERPRISE_PRODUCTS[index];
  const cycling = !reducedMotion && !pinned && !hidden && !blurred;
  useEffect(() => {
    if (!cycling || hovering) return;
    const timer = setInterval(() => {
      if (!tabRefs.current.some((tab) => tab === document.activeElement)) {
        setIndex((n) => (n + 1) % ENTERPRISE_PRODUCTS.length);
      }
    }, 4000);
    return () => clearInterval(timer);
  }, [cycling, hovering]);

  const select = (i) => {
    if (i === index && pinned && !reducedMotion) {
      setPinned(false);
      return;
    }
    setIndex(i);
    setPinned(true);
  };

  const toggleTour = () => {
    setPinned((p) => !p);
  };

  const onTabKey = (e, i) => {
    if (e.key !== "ArrowLeft" && e.key !== "ArrowRight" && e.key !== "Home" && e.key !== "End") return;
    e.preventDefault();
    const len = ENTERPRISE_PRODUCTS.length;
    const next =
      e.key === "Home"
        ? 0
        : e.key === "End"
          ? len - 1
          : (i + (e.key === "ArrowRight" ? 1 : len - 1)) % len;
    setIndex(next);
    setPinned(true);
    requestAnimationFrame(() => tabRefs.current[next]?.focus());
  };

  return (
    <div className="body ent-page">
      <section
        className="ent-showcase surface"
        style={{ "--prod-c": current.color }}
        onPointerEnter={() => setHovering(true)}
        onPointerLeave={() => setHovering(false)}
      >
        <div className="ent-stage">
          <div className="ent-logos" role="tablist" aria-label="Footnote Enterprise modules">
            {ENTERPRISE_PRODUCTS.map((p, i) => {
              const isActive = i === index;
              return (
                <div key={p.id} className={`ent-tile-wrap${isActive ? " is-active" : ""}`} role="presentation">
                  <button
                    ref={(el) => {
                      tabRefs.current[i] = el;
                    }}
                    type="button"
                    role="tab"
                    id={`ent-tab-${p.id}`}
                    aria-selected={isActive}
                    aria-controls="ent-panel"
                    tabIndex={isActive ? 0 : -1}
                    aria-label={p.name}
                    className={`ent-tile${isActive ? " is-active" : ""}${isActive && cycling ? " is-cycling" : ""}${hovering ? " is-paused" : ""}`}
                    style={{ "--tile-c": p.color, "--tilt": `${p.tilt}deg`, "--dy": `${p.offsetY}px` }}
                    onClick={() => select(i)}
                    onKeyDown={(e) => onTabKey(e, i)}
                  >
                    <span className="ent-tile-ic" aria-hidden="true">
                      <p.Mark />
                    </span>
                    {isActive && (
                      <svg key={current.id} className="ent-contour" viewBox="0 0 80 80" aria-hidden="true">
                        <path
                          className="ent-contour-track"
                          d="M 40,2 H 51 C 75.5,2 78,4.5 78,29 V 51 C 78,75.5 75.5,78 51,78 H 29 C 4.5,78 2,75.5 2,51 V 29 C 2,4.5 4.5,2 29,2 Z"
                          pathLength="100"
                        />
                        <path
                          className="ent-contour-bar"
                          d="M 40,2 H 51 C 75.5,2 78,4.5 78,29 V 51 C 78,75.5 75.5,78 51,78 H 29 C 4.5,78 2,75.5 2,51 V 29 C 2,4.5 4.5,2 29,2 Z"
                          pathLength="100"
                        />
                      </svg>
                    )}
                  </button>
                  <span className="ent-tile-name" aria-hidden="true">
                    {p.name}
                  </span>
                </div>
              );
            })}
          </div>
        </div>

        <div id="ent-panel" role="tabpanel" aria-labelledby={`ent-tab-${current.id}`} className="ent-detail">
          <div className="ent-meta">
            <span className="ent-kicker">Footnote Enterprise · Planned module</span>
            <div className="ent-controls">
              <span className="mono dimmed small">
                {String(index + 1).padStart(2, "0")} / {String(ENTERPRISE_PRODUCTS.length).padStart(2, "0")}
              </span>
              <span className="ent-dots" aria-hidden="true">
                {ENTERPRISE_PRODUCTS.map((p, i) => (
                  <span key={p.id} className={i === index ? "on" : ""} />
                ))}
              </span>
              {!reducedMotion && (
                <button type="button" className="btn ent-tour-btn" onClick={toggleTour}>
                  {pinned ? "Resume tour" : "Pause tour"}
                </button>
              )}
            </div>
          </div>

          <div className="ent-copy">
            <h2 className="ent-title">{current.name}</h2>
            <p className="ent-tagline">{current.tagline}</p>
            <p className="ent-summary">{current.summary}</p>
            <ul className="ent-features">
              {current.features.map((f) => (
                <li key={f}>{f}</li>
              ))}
            </ul>
          </div>
        </div>
      </section>

      <p className="ent-note">
        Footnote One stays free and complete for one person or a small team. Nothing here is locked in Footnote One, and Footnote One never asks you to upgrade.
      </p>
    </div>
  );
}
