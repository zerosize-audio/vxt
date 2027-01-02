// The drawings of the guide. The gestures, ranges and curves are those of crates/plugin/src/native_ui.
"use strict";

const clamp = (v, lo, hi) => Math.min(hi, Math.max(lo, v));
const SVG = "http://www.w3.org/2000/svg";
const node = (name, attrs, parent) => {
  const el = document.createElementNS(SVG, name);
  for (const [k, v] of Object.entries(attrs)) el.setAttribute(k, v);
  parent?.append(el);
  return el;
};
/** The pointer in the units of `svg`. */
const at = (svg, e) => {
  const r = svg.getBoundingClientRect(), b = svg.viewBox.baseVal;
  return [((e.clientX - r.left) / r.width) * b.width, ((e.clientY - r.top) / r.height) * b.height];
};

/** A value ring, with the editor's gestures: drag 220 px for the whole range (900 with Shift), scroll,
 * double-click to type, Alt-click to reset. */
function ring(parent, { label, min = 0, max = 127, value = 0, signed = false, change = () => {} }) {
  const start = value, root = document.createElement("div");
  root.className = "ring";
  const svg = node("svg", { viewBox: "0 0 92 92", role: "slider", tabindex: 0, "aria-label": label, "aria-valuemin": min, "aria-valuemax": max }, root);
  node("circle", { cx: 46, cy: 46, r: 40 }, svg);
  const dot = node("circle", { class: "dot", r: 4 }, svg), text = node("text", { x: 46, y: 53 }, svg);
  root.append(label);
  parent.append(root);
  const show = () => {
    const a = ((value - min) / (max - min) - 0.5) * 1.5 * Math.PI, v = Math.round(value);
    dot.setAttribute("cx", 46 + 40 * Math.sin(a));
    dot.setAttribute("cy", 46 - 40 * Math.cos(a));
    text.textContent = signed && v > 0 ? `+${v}` : v;
    svg.setAttribute("aria-valuenow", v);
  };
  const set = (v, tell = true) => { value = clamp(v, min, max); show(); if (tell) change(Math.round(value)); };
  let from = null;
  svg.addEventListener("pointerdown", e => {
    if (e.altKey) return set(start);
    svg.setPointerCapture(e.pointerId);
    from = e.clientY;
    root.classList.add("held");
  });
  svg.addEventListener("pointermove", e => {
    if (from === null) return;
    set(value + ((from - e.clientY) / (e.shiftKey ? 900 : 220)) * (max - min));
    from = e.clientY;
  });
  for (const end of ["pointerup", "pointercancel"]) svg.addEventListener(end, () => { from = null; root.classList.remove("held"); });
  // Only a ring that was clicked takes the wheel, so the page still scrolls over the others.
  svg.addEventListener("wheel", e => {
    if (document.activeElement !== svg || !e.deltaY) return;
    e.preventDefault();
    set(Math.round(value) - Math.sign(e.deltaY));
  }, { passive: false });
  svg.addEventListener("keydown", e => {
    const step = { ArrowUp: 1, ArrowRight: 1, ArrowDown: -1, ArrowLeft: -1, PageUp: 10, PageDown: -10, Home: -Infinity, End: Infinity }[e.key];
    if (step) { e.preventDefault(); set(Math.round(value) + step); }
    if (e.key === "Enter") { e.preventDefault(); type(); }
  });
  const type = () => {
    if (root.querySelector("input")) return;
    const field = document.createElement("input");
    field.value = text.textContent;
    field.setAttribute("aria-label", `${label}, type a value`);
    root.append(field);
    field.select();
    const close = focus => { field.onblur = null; field.remove(); if (focus) svg.focus(); };
    field.onblur = () => close(false);
    field.addEventListener("keydown", e => {
      if (e.key === "Escape") close(true);
      if (e.key !== "Enter") return;
      const v = field.value.trim() === "" ? NaN : Number(field.value);
      if (Number.isFinite(v)) { set(v); close(true); } else field.classList.add("bad");
    });
  };
  svg.addEventListener("dblclick", e => { if (!e.altKey) type(); });
  show();
  return { set, get: () => Math.round(value) };
}

/** Words of which one is chosen. */
function pick(parent, name, words, chosen, change) {
  const box = document.createElement("div");
  box.className = "pick";
  box.setAttribute("role", "group");
  box.setAttribute("aria-label", name);
  const buttons = words.map((word, i) => {
    const b = document.createElement("button");
    b.textContent = word;
    b.addEventListener("click", () => { mark(i); change(i); });
    box.append(b);
    return b;
  });
  const mark = i => buttons.forEach((b, k) => b.setAttribute("aria-pressed", String(k === i)));
  mark(chosen);
  parent.append(box);
}
const row = (parent, name = "row") => {
  const el = document.createElement("div");
  el.className = name;
  parent.append(el);
  return el;
};
const say = (parent, words) => {
  const p = document.createElement("p");
  p.className = "say";
  p.textContent = words;
  parent.append(p);
};
const dots = (svg, w, h, nx, ny) => {
  for (let i = 1; i < nx; i++) for (let j = 1; j < ny; j++) node("circle", { class: "g", cx: (w * i) / nx, cy: (h * j) / ny, r: 1.2 }, svg);
};

const TOYS = {
  value(root) {
    const own = row(root);
    ring(own, { label: "CUTOFF", value: 82 });
    ring(own, { label: "FORMANT", min: -63, max: 63, value: -8, signed: true });
    ring(own, { label: "LEVEL", value: 127 });
  },

  // page_filter.rs: response, quality and height_of.
  filter(root) {
    const W = 800, H = 260;
    let mode = 0;
    const svg = node("svg", { viewBox: `0 0 ${W} ${H}`, role: "img", "aria-label": "The filter's response" }, root);
    dots(svg, W, H, 16, 6);
    const line = node("path", { class: "line" }, svg), spot = node("circle", { class: "node", r: 6 }, svg);
    const hit = node("rect", { class: "hit", width: W, height: H }, svg);
    const height = (x, cut, q) => {
      const w = 10 ** (3 * (x - cut)), w2 = w * w, den = Math.max(Math.hypot(1 - w2, w / q), 1e-6);
      const amp = [1 / den, w / q / den, w2 / den, Math.abs(1 - w2) / den, den ** -2, den ** -3][mode];
      return clamp((20 * Math.log10(Math.max(amp, 1e-4)) + 30) / 48, 0, 1);
    };
    const show = () => {
      const cut = cutoff.get() / 127, q = 0.6 + 7.4 * (reso.get() / 127) ** 2;
      const y = x => H - 8 - height(x, cut, q) * (H - 16);
      let d = "";
      for (let i = 0; i <= 200; i++) d += `${i ? "L" : "M"}${(i / 200) * W} ${y(i / 200).toFixed(1)}`;
      line.setAttribute("d", d);
      spot.setAttribute("cx", cut * W);
      spot.setAttribute("cy", y(cut));
    };
    const own = row(root);
    const cutoff = ring(own, { label: "CUTOFF", value: 78, change: () => show() });
    const reso = ring(own, { label: "RESONANCE", value: 62, change: () => show() });
    pick(own, "MODE", ["LPF", "BPF", "HPF", "PKG", "LPF2", "LPF3"], 0, i => { mode = i; show(); });
    const move = e => { const [x, y] = at(svg, e); cutoff.set((x / W) * 127); reso.set((1 - y / H) * 127); };
    hit.addEventListener("pointerdown", e => { hit.setPointerCapture(e.pointerId); move(e); });
    hit.addEventListener("pointermove", e => { if (hit.hasPointerCapture(e.pointerId)) move(e); });
    show();
  },

  envelope(root) {
    const W = 800, H = 240, BASE = 212, TOP = 28, LEFT = 24, SPAN = 180, HOLD = 130;
    const svg = node("svg", { viewBox: `0 0 ${W} ${H}`, role: "img", "aria-label": "The envelope: attack, decay, sustain and release" }, root);
    dots(svg, W, H, 20, 6);
    node("path", { class: "base", d: `M0 ${BASE}H${W}` }, svg);
    const line = node("path", { class: "line" }, svg);
    const own = row(root), rings = {};
    for (const [label, value] of [["ATTACK", 30], ["DECAY", 58], ["SUSTAIN", 72], ["RELEASE", 64]]) rings[label] = ring(own, { label, value, change: () => show() });
    const nodes = [0, 1, 2].map(() => node("circle", { class: "node", r: 8 }, svg));
    const points = () => {
      const [a, d, s, r] = Object.values(rings).map(k => k.get() / 127);
      const top = [LEFT + a * SPAN, TOP], sus = [top[0] + d * SPAN, BASE - s * (BASE - TOP)];
      return [top, sus, [sus[0] + HOLD, sus[1]], [sus[0] + HOLD + r * SPAN, BASE]];
    };
    const show = () => {
      const [top, sus, off, end] = points();
      line.setAttribute("d", `M${[[LEFT, BASE], top, sus, off, end].map(p => p.join(" ")).join("L")}H${W}`);
      [top, sus, end].forEach((p, i) => { nodes[i].setAttribute("cx", p[0]); nodes[i].setAttribute("cy", p[1]); });
    };
    nodes.forEach((n, i) => {
      n.addEventListener("pointerdown", e => n.setPointerCapture(e.pointerId));
      n.addEventListener("pointermove", e => {
        if (!n.hasPointerCapture(e.pointerId)) return;
        const [x, y] = at(svg, e), [top, , off] = points();
        if (i === 0) rings.ATTACK.set(((x - LEFT) / SPAN) * 127);
        if (i === 1) { rings.DECAY.set(((x - top[0]) / SPAN) * 127); rings.SUSTAIN.set(((BASE - y) / (BASE - TOP)) * 127); }
        if (i === 2) rings.RELEASE.set(((x - off[0]) / SPAN) * 127);
      });
    });
    show();
  },

  // random.rs: every value goes AMOUNT of the way to a random one.
  random(root) {
    const grid = row(root, "many");
    const names = ["TIME", "FORMANT", "PITCH", "FAT", "ATTACK", "DECAY", "SUSTAIN", "RELEASE", "CUTOFF", "RESO", "DRIVE", "TONE", "RATE", "DELAY", "LEVEL", "PAN"];
    const first = [75, 55, 64, 72, 28, 46, 84, 40, 82, 44, 64, 100, 65, 20, 112, 64];
    const rings = names.map((label, i) => ring(grid, { label, value: first[i] }));
    const own = row(root);
    const amount = ring(own, { label: "AMOUNT %", max: 100, value: 25 });
    const button = (word, act) => {
      const b = document.createElement("button");
      b.className = "key";
      b.textContent = word;
      b.addEventListener("click", act);
      own.append(b);
      return b;
    };
    let before = null;
    button("RANDOM", () => {
      before = rings.map(r => r.get());
      rings.forEach((r, i) => r.set(before[i] + (Math.random() * 127 - before[i]) * (amount.get() / 100)));
      undo.disabled = false;
    });
    const undo = button("UNDO", () => { rings.forEach((r, i) => r.set(before[i])); undo.disabled = true; });
    undo.disabled = true;
  },

  // page_arp.rs: a press on an empty step places the brush, on a filled one clears it; a drag goes on.
  arp(root) {
    const LINES = ["C5", "A#4", "G4", "F4", "D#4", "D4", "C4", "C3"], STEPS = 16, CW = 46, CH = 30, X = 64;
    const W = X + STEPS * CW, H = LINES.length * CH + 26;
    const steps = LINES.map(() => Array(STEPS).fill(0));
    [[7, 0, 127], [7, 1, -1], [7, 2, -1], [6, 2, 96], [4, 4, 96], [2, 6, 127], [2, 7, -1], [1, 9, 64], [4, 10, 96], [7, 8, 127], [0, 12, 127], [0, 13, -1], [2, 14, 64], [3, 15, 32]].forEach(([l, s, v]) => { steps[l][s] = v; });
    let brush = 3, stroke = null;
    const BRUSH = [0, 32, 64, 96, 127, -1];
    const svg = node("svg", { viewBox: `0 0 ${W} ${H}`, class: "steps16", role: "img", "aria-label": "Eight lines and sixteen steps of an arpeggio pattern" }, root);
    for (let s = 0; s < STEPS; s += 4) node("text", { x: X + s * CW + CW / 2, y: 17, "text-anchor": "middle", style: "font-size:12px" }, svg).textContent = s + 1;
    const cells = LINES.map((name, l) => {
      node("text", { x: X - 14, y: 26 + l * CH + 20, "text-anchor": "end", style: "font-size:13px" }, svg).textContent = name;
      return steps[l].map((_, s) => {
        node("rect", { class: s % 4 ? "" : "beat", x: X + s * CW, y: 26 + l * CH, width: CW, height: CH }, svg);
        return node("rect", {}, svg);
      });
    });
    const show = (l, s) => {
      const v = steps[l][s], c = cells[l][s], tall = v < 0 ? 3 : Math.max((v / 127) * (CH - 6), 2);
      c.setAttribute("class", v < 0 ? "t" : "v");
      c.setAttribute("x", X + s * CW + (v < 0 ? -4 : 4));
      c.setAttribute("y", 26 + (l + 1) * CH - tall - 3);
      c.setAttribute("width", v ? (v < 0 ? CW + 4 : CW - 8) : 0);
      c.setAttribute("height", v ? tall : 0);
    };
    const spot = e => {
      const [x, y] = at(svg, e), s = Math.floor((x - X) / CW), l = Math.floor((y - 26) / CH);
      return s >= 0 && s < STEPS && l >= 0 && l < LINES.length ? [l, s] : null;
    };
    const paint = e => {
      const p = spot(e);
      if (!p || Boolean(steps[p[0]][p[1]]) === (stroke !== 0)) return;
      steps[p[0]][p[1]] = stroke;
      show(...p);
    };
    svg.addEventListener("pointerdown", e => {
      const p = spot(e);
      if (!p) return;
      svg.setPointerCapture(e.pointerId);
      stroke = steps[p[0]][p[1]] ? 0 : BRUSH[brush];
      paint(e);
    });
    svg.addEventListener("pointermove", e => { if (stroke !== null && svg.hasPointerCapture(e.pointerId)) paint(e); });
    for (const end of ["pointerup", "pointercancel"]) svg.addEventListener(end, () => { stroke = null; });
    steps.forEach((line, l) => line.forEach((_, s) => show(l, s)));
    const own = row(root);
    own.append("BRUSH");
    pick(own, "BRUSH", ["0", "32", "64", "96", "127", "TIE"], brush, i => { brush = i; });
    say(root, "A part of the page: it has 16 lines and 32 steps.");
  },
};
for (const root of document.querySelectorAll(".toy")) TOYS[root.dataset.toy](root);

// A number on the drawing and its line in the legend light up together.
for (const a of document.querySelectorAll(".front a")) {
  const own = document.querySelector(a.getAttribute("href"));
  for (const el of [a, own]) {
    el.addEventListener("pointerenter", () => [a, own].forEach(x => x.classList.add("hot")));
    el.addEventListener("pointerleave", () => [a, own].forEach(x => x.classList.remove("hot")));
  }
}

// Dark as the editor is, or light.
const looks = document.querySelectorAll(".look button");
const look = light => {
  document.documentElement.classList.toggle("light", light);
  looks.forEach(b => b.setAttribute("aria-pressed", String((b.dataset.look === "light") === light)));
};
looks.forEach(b => b.addEventListener("click", () => {
  look(b.dataset.look === "light");
  try { localStorage.setItem("vxt-look", b.dataset.look); } catch { /* not kept */ }
}));
look(document.documentElement.classList.contains("light"));

// The index follows the page.
const links = new Map([...document.querySelectorAll(".index a")].map(a => [a.getAttribute("href").slice(1), a]));
const parts = [...links.keys()].map(id => document.getElementById(id));
let here = null;
const follow = () => {
  const end = innerHeight + scrollY >= document.documentElement.scrollHeight - 4;
  const now = end ? parts.at(-1) : parts.findLast(p => p.getBoundingClientRect().top < 160);
  const a = now ? links.get(now.id) : null;
  if (a === here) return;
  here?.classList.remove("here");
  here = a;
  if (!a) return;
  a.classList.add("here");
  const list = a.parentElement;
  if (list.scrollWidth > list.clientWidth) list.scrollLeft = a.offsetLeft - 20;
};
addEventListener("scroll", follow, { passive: true });
follow();
