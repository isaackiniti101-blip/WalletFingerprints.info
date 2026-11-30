const LADDER = [
  { title: "All transactions", key: null },
  { title: "Version", key: "version" },
  { title: "Sequence", key: "seq" },
  { title: "Locktime", key: "lock" },
  { title: "Input order", key: "input_order" },
  { title: "Output order", key: "output_order" },
  { title: "Script", key: "family" },
  { title: "Sighash", key: "sighash" },
  { title: "Low-R grinding", key: "lowr" },
  { title: "Data Carrying Mechanism", key: "data" },
  { title: "Fingerprint", key: "state" },
];

const PALETTE = [
  "#e4dcc8",
  "#e07a5f",
  "#7dba9a",
  "#7aa2c4",
  "#d4c15a",
  "#c45d7a",
  "#9b84d6",
  "#e3a15a",
  "#8eb8b0",
  "#d48ab0",
  "#a3b86c",
  "#6f8f6a",
];
const LABEL_COLORS = [
  "#f2efe6",
  "#e07a5f",
  "#7dba9a",
  "#7aa2c4",
  "#d4c15a",
  "#c45d7a",
  "#9b84d6",
];

function clusterLabel(key, value, fps) {
  if (!key || value === "all" || value == null) return "All transactions";
  if (key === "state") return fingerprintWords(fps[0]).join(" · ");
  return facetLabel(key, value);
}
const CELL = 3;
const GAP = 1;
const STRIDE = CELL + GAP;

let payload,
  total,
  unit = "transactions",
  depth = 0,
  path = [],
  hover = null,
  join = "and";
const filters = {};
FACETS.forEach(([k]) => {
  filters[k] = new Set();
});
function loadLabels() {
  try {
    const parsed = JSON.parse(localStorage.getItem("fp-labels") || "[]");
    return Array.isArray(parsed) ? parsed : [];
  } catch (err) {
    return [];
  }
}
// Labels are disabled for now to declutter the UI.
// let labels = loadLabels();
let labels = [];

const canvas = document.getElementById("field");
const ctx = canvas.getContext("2d");
let groups = [];
let viewN = 0;
let baseUnit = 0;
let homeS = 1;
let mode = "scale";
let colorOf = {};
let cam = { x: 28, y: 28, s: 1 };
let camTo = { x: 28, y: 28, s: 1 };
let animating = false;
let sizedFor = "";
let cellBudget = 1;
let pages = [];
let page = 0;
let pageKey = "";
let pagedFor = "";
let pageUnit = 0;
// Smallest camera scale the unpaged layout may need to fit the canvas.
const MIN_FIT = 0.75;
// Fewest boxes the smallest group on a page gets.
const MIN_CELLS = 16;

function colorForIndex(i) {
  if (i < PALETTE.length) return PALETTE[i];
  const hue = (i * 47) % 360;
  const light = 58 + (i % 3) * 8;
  return `hsl(${hue} 38% ${light}%)`;
}

function assignColors() {
  colorOf = {};
  for (const [key] of FACETS) {
    const counts = new Map();
    for (const fp of payload.fingerprints) {
      if (fp[key] == null || fp[key] === "") continue;
      counts.set(fp[key], (counts.get(fp[key]) || 0) + fp.n);
    }
    [...counts.entries()]
      .filter(([value]) => value != null && value !== "")
      .sort((a, b) => b[1] - a[1])
      .forEach(([value], i) => {
        colorOf[`${key}:${value}`] = colorForIndex(i);
      });
  }
  payload.fingerprints.forEach((fp, i) => {
    colorOf[`state:${fp.state}`] = colorForIndex(i);
  });
}

function passes(fp) {
  for (const step of path) {
    if (fp[step.key] !== step.value) return false;
  }
  const hits = [];
  for (const [key, set] of Object.entries(filters)) {
    if (!set.size || path.some((step) => step.key === key)) continue;
    hits.push(set.has(fp[key]));
  }
  if (!hits.length) return true;
  return join === "or" ? hits.some(Boolean) : hits.every(Boolean);
}

function labelHits(fp, label) {
  const hits = [];
  for (const step of label.path || []) hits.push(fp[step.key] === step.value);
  for (const [key, vals] of Object.entries(label.filters || {})) {
    if (vals.length) hits.push(vals.includes(fp[key]));
  }
  if (!hits.length) return false;
  return (label.join || "and") === "or"
    ? hits.some(Boolean)
    : hits.every(Boolean);
}

function labelOf(fp) {
  for (const label of labels) if (labelHits(fp, label)) return label;
  return null;
}

function sizeCanvas() {
  const dpr = window.devicePixelRatio || 1;
  const w = canvas.clientWidth;
  const h = canvas.clientHeight;
  canvas.width = Math.max(1, Math.round(w * dpr));
  canvas.height = Math.max(1, Math.round(h * dpr));
  const key = `${w}x${h}`;
  if (key !== sizedFor || !baseUnit) {
    sizedFor = key;
    const availW = Math.max(STRIDE, w - 56);
    const availH = Math.max(STRIDE, h - 64);
    cellBudget = Math.max(
      1,
      Math.floor((availW / STRIDE) * (availH / STRIDE) * 0.9),
    );
    baseUnit = Math.max(1, Math.round(total / cellBudget));
    homeS = 1;
  }
}

function layoutGroups() {
  const matched = payload.fingerprints.filter(passes);
  viewN = matched.reduce((s, r) => s + r.n, 0);
  const spec = LADDER[depth];
  const buckets = new Map();
  for (const fp of matched) {
    const value = spec.key ? fp[spec.key] : "all";
    if (!buckets.has(value)) buckets.set(value, []);
    buckets.get(value).push(fp);
  }
  const clump = spec.key || "version";
  const seeds = [...buckets.entries()]
    .map(([value, fps]) => {
      const rank = new Map();
      for (const fp of fps)
        rank.set(fp[clump], (rank.get(fp[clump]) || 0) + fp.n);
      fps.sort((a, b) => rank.get(b[clump]) - rank.get(a[clump]) || b.n - a.n);
      return {
        value,
        fps,
        n: fps.reduce((s, r) => s + r.n, 0),
        color: spec.key
          ? colorOf[`${spec.key}:${value}`] || "#8e8a82"
          : "#e4dcc8",
      };
    })
    .sort((a, b) => b.n - a.n);

  const key = JSON.stringify([
    depth,
    path,
    join,
    FACETS.map(([k]) => [...filters[k]]),
  ]);
  if (key !== pageKey) {
    pageKey = key;
    page = 0;
  }
  if (`${key}@${sizedFor}` !== pagedFor) {
    pagedFor = `${key}@${sizedFor}`;
    pages = paginate(seeds);
    page = Math.min(page, pages.length - 1);
  }
  pageUnit = pages[page].u;
  const rowLimit =
    mode === "side" ? Math.max(canvas.clientWidth * 3, 2400) : scaleRowLimit();
  groups = place(pages[page].list, pageUnit, rowLimit);
  renderPager();
}

function scaleRowLimit() {
  return Math.max(STRIDE * 8, canvas.clientWidth - 56);
}

function fits(list, u, minScale) {
  const b = bounds(place(list, u, scaleRowLimit()));
  return (
    Math.min(
      (canvas.clientWidth - 48) / b.w,
      (canvas.clientHeight - 48) / b.h,
    ) >= minScale
  );
}

// Smallest unit at which the list fits the canvas unzoomed, or null if it never does.
function unitToFit(list) {
  const most = list[0].n;
  if (!fits(list, most, 1)) return null;
  let lo =
    Math.max(1, Math.round(list.reduce((s, g) => s + g.n, 0) / cellBudget)) - 1;
  let hi = most;
  while (hi - lo > 1) {
    const mid = Math.floor((lo + hi) / 2);
    if (fits(list, mid, 1)) hi = mid;
    else lo = mid;
  }
  return hi;
}

// Each page takes the most groups that fit the canvas at the page's own scale
// while the smallest still gets MIN_CELLS boxes.
function paginate(seeds) {
  if (!seeds.length || fits(seeds, baseUnit, MIN_FIT))
    return [{ list: seeds, u: baseUnit }];
  const out = [];
  for (let s = 0; s < seeds.length;) {
    const ok = (c) => {
      const list = seeds.slice(s, s + c);
      const u = unitToFit(list);
      return u != null && (u === 1 || list[list.length - 1].n / u >= MIN_CELLS);
    };
    let lo = 1;
    let hi = 2;
    while (s + hi <= seeds.length && ok(hi)) {
      lo = hi;
      hi *= 2;
    }
    hi = Math.min(hi, seeds.length - s + 1);
    while (hi - lo > 1) {
      const mid = (lo + hi) >> 1;
      if (ok(mid)) lo = mid;
      else hi = mid;
    }
    const list = seeds.slice(s, s + lo);
    out.push({ list, u: unitToFit(list) || list[0].n });
    s += lo;
  }
  return out;
}

function renderPager() {
  document.getElementById("pager").hidden = pages.length < 2;
  document.getElementById("page-num").textContent =
    `${page + 1} / ${pages.length}`;
  document.getElementById("page-prev").disabled = page === 0;
  document.getElementById("page-next").disabled = page === pages.length - 1;
  document.getElementById("scale-readout").textContent =
    `1 box = ${pageUnit.toLocaleString()} ${unit}`;
}

function place(seeds, u, rowLimit) {
  let x = 0;
  let y = 0;
  let rowH = 0;
  return seeds.map((g) => {
    const cells = Math.max(1, Math.round(g.n / u));
    const cols = Math.max(1, Math.ceil(Math.sqrt(cells * 1.5)));
    const rows = Math.ceil(cells / cols);
    const gw = cols * STRIDE - GAP;
    const gh = rows * STRIDE - GAP;
    if (x > 0 && x + gw > rowLimit) {
      x = 0;
      y += rowH + 22;
      rowH = 0;
    }
    const box = { ...g, cells, x, y: y + 18, cols, rows, gw, gh };
    x += gw + 18;
    rowH = Math.max(rowH, gh + 16);
    return box;
  });
}

function bounds(list) {
  let minX = Infinity;
  let minY = Infinity;
  let maxX = -Infinity;
  let maxY = -Infinity;
  for (const g of list) {
    minX = Math.min(minX, g.x);
    minY = Math.min(minY, g.y - 16);
    maxX = Math.max(maxX, g.x + g.gw);
    maxY = Math.max(maxY, g.y + g.gh);
  }
  if (!list.length) return { minX: 0, minY: 0, w: 1, h: 1 };
  return {
    minX,
    minY,
    w: Math.max(1, maxX - minX),
    h: Math.max(1, maxY - minY),
  };
}

function frameOf(list, cap) {
  const w = canvas.clientWidth;
  const h = canvas.clientHeight;
  if (!list.length) return { x: 28, y: 28, s: homeS };
  const b = bounds(list);
  let s = Math.min((w - 48) / b.w, (h - 48) / b.h);
  if (cap) s = Math.min(s, homeS);
  return {
    s,
    x: (w - b.w * s) / 2 - b.minX * s,
    y: (h - b.h * s) / 2 - b.minY * s,
  };
}

function homeCamera() {
  if (!groups.length) return { x: 28, y: 28, s: homeS };
  const b = bounds(groups);
  return { s: homeS, x: 28 - b.minX * homeS, y: 28 - b.minY * homeS };
}

function aim(snap) {
  if (mode === "zoom") camTo = frameOf(groups, false);
  else if (mode === "side") camTo = frameOf(groups, true);
  else camTo = homeCamera();
  document
    .getElementById("mode-scale")
    .classList.toggle("on", mode === "scale");
  document.getElementById("mode-side").classList.toggle("on", mode === "side");
  if (snap) {
    cam = { ...camTo };
    draw();
  } else animate();
}

function animate() {
  if (animating) return;
  animating = true;
  const step = () => {
    cam.x += (camTo.x - cam.x) * 0.045;
    cam.y += (camTo.y - cam.y) * 0.045;
    cam.s += (camTo.s - cam.s) * 0.045;
    draw();
    const done =
      Math.abs(cam.s - camTo.s) < 0.004 &&
      Math.abs(cam.x - camTo.x) < 0.5 &&
      Math.abs(cam.y - camTo.y) < 0.5;
    if (done) {
      cam = { ...camTo };
      draw();
      animating = false;
    } else requestAnimationFrame(step);
  };
  requestAnimationFrame(step);
}

function layout(opts = {}) {
  sizeCanvas();
  layoutGroups();
  aim(!opts.animate);
  renderReadout();
  renderLadder();
  renderFilters();
  writeUrl();
}

function paintMark(x, y, span, accent) {
  const splits = Math.max(1, Math.floor(span / 3.25));
  if (splits === 1) {
    ctx.fillRect(x, y, span, span);
    if (accent) {
      ctx.fillStyle = accent;
      ctx.fillRect(x, y, span, Math.max(1, span * 0.22));
    }
    return;
  }
  const gap = Math.min(1, (span / splits) * 0.2);
  const size = (span - gap * (splits - 1)) / splits;
  const step = size + gap;
  for (let iy = 0; iy < splits; iy += 1) {
    for (let ix = 0; ix < splits; ix += 1) {
      ctx.fillRect(x + ix * step, y + iy * step, size, size);
    }
  }
  if (accent) {
    ctx.fillStyle = accent;
    ctx.fillRect(x, y, span, Math.max(1, size * 0.35));
  }
}

function draw() {
  const dpr = window.devicePixelRatio || 1;
  const w = canvas.clientWidth;
  const h = canvas.clientHeight;
  ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
  ctx.clearRect(0, 0, w, h);
  ctx.textBaseline = "top";
  const labels = [];
  const span = CELL * cam.s;
  const viewL = -cam.x / cam.s - STRIDE;
  const viewT = -cam.y / cam.s - STRIDE;
  const viewR = (w - cam.x) / cam.s + STRIDE;
  const viewB = (h - cam.y) / cam.s + STRIDE;
  for (const g of groups) {
    const hot = hover === g;
    const title = clusterLabel(LADDER[depth].key || "version", g.value, g.fps);
    labels.push({
      text: title,
      x: cam.x + g.x * cam.s,
      y: cam.y + g.y * cam.s - 14,
      w: g.gw * cam.s,
      n: g.n,
      hot,
    });
    if (g.x + g.gw < viewL || g.y + g.gh < viewT || g.x > viewR || g.y > viewB)
      continue;
    let i = 0;
    g.fps.forEach((fp, fi) => {
      let n =
        fi === g.fps.length - 1
          ? g.cells - i
          : Math.round((fp.n / g.n) * g.cells);
      n = Math.max(0, Math.min(n, g.cells - i));
      const lab = labelOf(fp);
      const fill = g.color;
      ctx.fillStyle = fill;
      for (let k = 0; k < n; k += 1) {
        const idx = i + k;
        const cx = g.x + (idx % g.cols) * STRIDE;
        const cy = g.y + Math.floor(idx / g.cols) * STRIDE;
        if (cx < viewL || cy < viewT || cx > viewR || cy > viewB) continue;
        paintMark(
          cam.x + cx * cam.s,
          cam.y + cy * cam.s,
          span,
          lab ? lab.color : null,
        );
        if (lab) ctx.fillStyle = fill;
      }
      i += n;
    });
    if (hot) {
      ctx.strokeStyle = "#e6e1d4";
      ctx.lineWidth = 1;
      ctx.strokeRect(
        cam.x + (g.x - 1) * cam.s,
        cam.y + (g.y - 1) * cam.s,
        (g.gw + 2) * cam.s,
        (g.gh + 2) * cam.s,
      );
    }
  }
  ctx.font = '12px "IBM Plex Mono", ui-monospace, monospace';
  ctx.textBaseline = "top";
  const placed = [];
  // Larger groups claim label space first; a label may overflow its group into free space.
  labels.sort((a, b) => b.hot - a.hot || b.n - a.n);
  const free = (lab, tw) =>
    !placed.some(
      (p) =>
        lab.x < p.r + 6 && lab.x + tw > p.l - 6 && Math.abs(lab.y - p.y) < 13,
    );
  for (const lab of labels) {
    if (lab.y < 2) continue;
    let text = lab.text;
    let tw = ctx.measureText(text).width;
    if (!free(lab, tw)) {
      if (tw <= lab.w - 2) continue;
      // Fall back to the text truncated to the group's own width.
      while (text.length > 3 && tw > lab.w - 2) {
        text = text.slice(0, -1);
        tw = ctx.measureText(`${text}…`).width;
      }
      text = `${text}…`;
      if (tw > lab.w - 2 || !free(lab, tw)) continue;
    }
    ctx.fillStyle = lab.hot ? "#e6e1d4" : "#8d887b";
    ctx.fillText(text, lab.x, lab.y);
    placed.push({ l: lab.x, r: lab.x + tw, y: lab.y });
  }
}

function groupAt(px, py) {
  const x = (px - cam.x) / cam.s;
  const y = (py - cam.y) / cam.s;
  for (const g of groups) {
    if (x >= g.x && y >= g.y && x <= g.x + g.gw && y <= g.y + g.gh) return g;
  }
  return null;
}

function setDepth(next) {
  depth = Math.max(0, Math.min(LADDER.length - 1, next));
  const allowed = new Set(LADDER.slice(1, depth).map((l) => l.key));
  for (const step of path) {
    if (!allowed.has(step.key)) filters[step.key].delete(step.value);
  }
  path = path.filter((p) => allowed.has(p.key));
  hover = null;
  if (mode === "zoom") mode = depth === 0 ? "scale" : "side";
  layout({ animate: true });
}

function dive(group) {
  const spec = LADDER[depth];
  const screen = {
    x: cam.x + group.x * cam.s,
    y: cam.y + (group.y - 16) * cam.s,
    w: Math.max(8, group.gw * cam.s),
    h: Math.max(8, (group.gh + 16) * cam.s),
  };
  const canDescend = spec.key && depth < LADDER.length - 1;
  if (canDescend) {
    filters[spec.key].clear();
    filters[spec.key].add(group.value);
    path = path.filter((p) => p.key !== spec.key);
    path.push({ key: spec.key, value: group.value });
    depth += 1;
  }
  mode = "zoom";
  hover = null;
  sizeCanvas();
  layoutGroups();
  if (!canDescend) hover = groups.find((g) => g.value === group.value) || null;
  const b = bounds(canDescend ? groups : [group]);
  const s0 = Math.min(screen.w / b.w, screen.h / b.h);
  cam = { s: s0, x: screen.x - b.minX * s0, y: screen.y - b.minY * s0 };
  camTo = frameOf(
    canDescend ? groups : groups.filter((g) => g.value === group.value),
    false,
  );
  document.getElementById("mode-scale").classList.remove("on");
  document.getElementById("mode-side").classList.remove("on");
  renderReadout();
  renderLadder();
  renderFilters();
  writeUrl();
  animate();
}

function shareText(n) {
  const p = total ? n / total : 0;
  const oneIn = oneInCount(p);
  return { p, oneIn: oneIn == null ? "—" : oneIn };
}

function mixRow(key, value, p, text) {
  const row = document.createElement("div");
  row.className = "mix-row";
  const name = document.createElement("span");
  name.textContent = text || facetLabel(key, value);
  if (value != null) name.title = tipFor(key, value);
  const bar = document.createElement("span");
  bar.className = "mix-bar";
  const fill = document.createElement("i");
  fill.style.width = `${Math.max(1.5, Math.min(100, p * 100))}%`;
  if (value != null && colorOf[`${key}:${value}`])
    fill.style.background = colorOf[`${key}:${value}`];
  bar.append(fill);
  const pct = document.createElement("span");
  pct.className = "pct";
  pct.textContent =
    p >= 0.995 ? "100%" : `${(p * 100).toFixed(p < 0.1 ? 1 : 0)}%`;
  row.append(name, bar, pct);
  return row;
}

function renderMix(fps) {
  const el = document.getElementById("sel-mix");
  el.replaceChildren();
  const totalN = fps.reduce((sum, row) => sum + row.n, 0) || 1;
  const fixed = [];
  const blocks = [];
  for (const [key, title] of FACETS) {
    const counts = new Map();
    for (const fp of fps) {
      if (fp[key] == null || fp[key] === "") continue;
      counts.set(fp[key], (counts.get(fp[key]) || 0) + fp.n);
    }
    if (!counts.size) continue;
    if (counts.size === 1) {
      fixed.push(facetLabel(key, [...counts.keys()][0]));
      continue;
    }
    const ranked = [...counts.entries()].sort((a, b) => b[1] - a[1]);
    const block = document.createElement("div");
    block.className = "mix-facet";
    const h = document.createElement("h2");
    h.textContent = title;
    block.append(h);
    ranked
      .slice(0, 4)
      .forEach(([value, n]) => block.append(mixRow(key, value, n / totalN)));
    const rest = ranked.slice(4).reduce((sum, [, n]) => sum + n, 0);
    if (rest) block.append(mixRow(key, null, rest / totalN, "rest"));
    blocks.push(block);
  }
  if (!blocks.length) return;
  const head = document.createElement("p");
  head.className = "kicker";
  head.textContent = "Composition";
  el.append(head);
  if (fixed.length) {
    const line = document.createElement("p");
    line.className = "fixed";
    line.textContent = fixed.join(" · ");
    el.append(line);
  }
  blocks.forEach((block) => el.append(block));
}

function renderReadout() {
  const chosen = [];
  for (const [key, set] of Object.entries(filters)) {
    if (set.size)
      chosen.push([...set].map((v) => facetLabel(key, v)).join(" or "));
  }
  const glue = join === "or" ? " or " : " · ";
  const matched = payload.fingerprints.filter(passes);
  const fallback = chosen.join(glue) || `All ${unit}`;
  const target = hover
    ? {
        title: clusterLabel(LADDER[depth].key, hover.value, hover.fps),
        n: hover.n,
        fps: hover.fps,
      }
    : { title: fallback, n: viewN, fps: matched };
  const title = document.getElementById("sel-title");
  title.textContent = target.title || `All ${unit}`;
  title.title =
    hover && LADDER[depth].key && LADDER[depth].key !== "state"
      ? tipFor(LADDER[depth].key, hover.value)
      : "";
  const { p, oneIn } = shareText(target.n);
  document.getElementById("sel-ratio").textContent =
    target.n === total
      ? ""
      : typeof oneIn === "number"
        ? `1 out of ${oneIn.toLocaleString()}`
        : "—";
  document.getElementById("sel-share").textContent =
    `${target.n.toLocaleString()} ${unit} · ${(p * 100).toFixed(2)}%`;
  const note = document.getElementById("sel-note");
  const mix = document.getElementById("sel-mix");
  let noteText = "";
  if (hover && hover.value === "other")
    noteText = tipFor(LADDER[depth].key, hover.value);
  if (hover && hover.fps.length === 1 && LADDER[depth].key !== "state") {
    const words = fingerprintWords(hover.fps[0]).join(" · ");
    noteText = noteText ? `${noteText} ${words}` : words;
  } else if (!hover && matched.length === 1)
    noteText = fingerprintWords(matched[0]).join(" · ");
  note.textContent = noteText;
  if (hover && hover.fps.length > 1) renderMix(hover.fps);
  else mix.replaceChildren();
}

function renderLadder() {
  const nav = document.getElementById("ladder");
  nav.replaceChildren();
  LADDER.forEach((step, i) => {
    const b = document.createElement("button");
    b.type = "button";
    const picked = step.key && path.find((p) => p.key === step.key);
    b.className = i === depth ? "on" : picked ? "reached" : "";
    if (i === depth) b.setAttribute("aria-current", "step");
    const name = document.createElement("span");
    name.textContent = step.title;
    b.append(name);
    if (picked) {
      const val = document.createElement("small");
      val.textContent = facetLabel(step.key, picked.value);
      val.title = tipFor(step.key, picked.value);
      b.append(val);
    }
    b.onclick = () => setDepth(i);
    nav.append(b);
  });
}

function renderFilters() {
  const root = document.getElementById("filters");
  root.innerHTML = "";
  for (const [key, title] of FACETS) {
    const counts = new Map();
    for (const fp of payload.fingerprints) {
      if (fp[key] == null || fp[key] === "") continue;
      counts.set(fp[key], (counts.get(fp[key]) || 0) + fp.n);
    }
    const facet = document.createElement("div");
    const stepOn = LADDER[depth] && LADDER[depth].key === key;
    const picked = path.some((p) => p.key === key);
    facet.className =
      stepOn || picked || filters[key].size ? "facet on" : "facet";
    const h = document.createElement("h2");
    h.textContent = title;
    const opts = document.createElement("div");
    opts.className = "opts";
    const ranked = [...counts.entries()].sort((a, b) => b[1] - a[1]);
    const shown = ranked.slice(0, 8);
    for (const value of filters[key]) {
      if (!shown.some(([v]) => v === value))
        shown.push([value, counts.get(value) || 0]);
    }
    shown.forEach(([value, n]) => {
      const b = document.createElement("button");
      b.type = "button";
      b.textContent = facetLabel(key, value);
      b.className = filters[key].has(value) ? "on" : "";
      b.title = `${tipFor(key, value)} · ${((100 * n) / total).toFixed(1)}%`;
      b.onclick = () => {
        const step = path.find((p) => p.key === key);
        if (filters[key].has(value)) filters[key].delete(value);
        else filters[key].add(value);
        if (
          step &&
          !(filters[key].size === 1 && filters[key].has(step.value))
        ) {
          path = path.filter((p) => p.key !== key);
        }
        layout();
      };
      opts.append(b);
    });
    facet.append(h, opts);
    root.append(facet);
  }
}

function renderLabels() {
  const ul = document.getElementById("labels");
  ul.innerHTML = "";
  labels.forEach((label, i) => {
    const li = document.createElement("li");
    const sw = document.createElement("span");
    sw.className = "swatch";
    sw.style.background = label.color;
    const name = document.createElement("span");
    name.className = "name";
    name.textContent = label.name;
    name.onclick = () => {
      path = label.path.map((s) => ({ ...s }));
      FACETS.forEach(([k]) => filters[k].clear());
      for (const [k, vals] of Object.entries(label.filters || {})) {
        if (filters[k]) vals.forEach((v) => filters[k].add(v));
      }
      path = path.filter((step) => filters[step.key]);
      for (const step of path) filters[step.key].add(step.value);
      join = label.join || "and";
      document
        .getElementById("join-and")
        .classList.toggle("on", join === "and");
      document.getElementById("join-or").classList.toggle("on", join === "or");
      depth = path.reduce((deepest, step) => {
        const i = LADDER.findIndex((level) => level.key === step.key);
        return i >= 0 ? Math.max(deepest, i + 1) : deepest;
      }, 0);
      layout();
    };
    const del = document.createElement("button");
    del.type = "button";
    del.textContent = "Remove";
    del.onclick = () => {
      labels.splice(i, 1);
      localStorage.setItem("fp-labels", JSON.stringify(labels));
      renderLabels();
      layout();
    };
    li.append(sw, name, del);
    ul.append(li);
  });
}

const tip = document.getElementById("tip");

function placeTip(e) {
  if (!hover) {
    tip.hidden = true;
    return;
  }
  const r = canvas.getBoundingClientRect();
  const x = e.clientX - r.left;
  const y = e.clientY - r.top;
  const { p } = shareText(hover.n);
  tip.replaceChildren();
  // Facets every fingerprint in the group shares.
  const shared = FACETS.filter(([key]) =>
    hover.fps.every((fp) => fp[key] === hover.fps[0][key]),
  );
  if (shared.length) {
    const dl = document.createElement("dl");
    for (const [key, title] of shared) {
      const dt = document.createElement("dt");
      dt.textContent = title;
      const dd = document.createElement("dd");
      dd.textContent = facetLabel(key, hover.fps[0][key]);
      dl.append(dt, dd);
    }
    tip.append(dl);
  } else {
    const name = document.createElement("strong");
    name.textContent = clusterLabel(LADDER[depth].key, hover.value, hover.fps);
    tip.append(name);
  }
  const count = document.createElement("span");
  count.textContent = `${hover.n.toLocaleString()} ${unit} · ${(p * 100).toFixed(2)}%`;
  tip.append(count);
  tip.hidden = false;
  const flipX = x + 16 + tip.offsetWidth > r.width;
  const flipY = y + 16 + tip.offsetHeight > r.height;
  tip.style.left = `${flipX ? x - 12 - tip.offsetWidth : x + 16}px`;
  tip.style.top = `${flipY ? y - 12 - tip.offsetHeight : y + 16}px`;
}

canvas.addEventListener("mousemove", (e) => {
  const r = canvas.getBoundingClientRect();
  const g = groupAt(e.clientX - r.left, e.clientY - r.top);
  if (g !== hover) {
    hover = g;
    draw();
    renderReadout();
  }
  placeTip(e);
});
canvas.addEventListener("mouseleave", () => {
  hover = null;
  tip.hidden = true;
  draw();
  renderReadout();
});
canvas.addEventListener("click", (e) => {
  const r = canvas.getBoundingClientRect();
  const g = groupAt(e.clientX - r.left, e.clientY - r.top);
  if (g) dive(g);
  placeTip(e);
});
let wheelDepth = 0;

function wheelPixels(e) {
  const scale =
    e.deltaMode === 1 ? 16 : e.deltaMode === 2 ? canvas.clientHeight : 1;
  return { x: e.deltaX * scale, y: e.deltaY * scale };
}

canvas.addEventListener(
  "wheel",
  (e) => {
    if (e.target !== canvas) return;
    // Let the page scroll until the field section is snapped to the top.
    if (Math.abs(canvas.closest(".field").getBoundingClientRect().top) > 1)
      return;
    const { x, y } = wheelPixels(e);
    if (e.ctrlKey) {
      e.preventDefault();
      wheelDepth += y;
      if (Math.abs(wheelDepth) < 180) return;
      const dir = wheelDepth > 0 ? 1 : -1;
      wheelDepth = 0;
      setDepth(depth + dir);
      return;
    }
    wheelDepth = 0;
    e.preventDefault();
    const rect = canvas.getBoundingClientRect();
    cam.x -= x;
    cam.y -= y;
    camTo.x -= x;
    camTo.y -= y;
    hover = groupAt(e.clientX - rect.left, e.clientY - rect.top);
    draw();
    renderReadout();
    placeTip(e);
  },
  { passive: false },
);

// Labels are disabled for now to declutter the UI.
// document.getElementById("label-form").addEventListener("submit", (e) => {
//   e.preventDefault();
//   const input = document.getElementById("label-name");
//   const name = input.value.trim();
//   if (!name) return;
//   const spec = {};
//   for (const [k, set] of Object.entries(filters)) spec[k] = [...set];
//   labels.push({
//     name,
//     color: LABEL_COLORS[labels.length % LABEL_COLORS.length],
//     path: path.map((s) => ({ ...s })),
//     filters: spec,
//     join,
//   });
//   localStorage.setItem("fp-labels", JSON.stringify(labels));
//   input.value = "";
//   renderLabels();
//   layout();
// });

function setJoin(next) {
  join = next;
  document.getElementById("join-and").classList.toggle("on", join === "and");
  document.getElementById("join-or").classList.toggle("on", join === "or");
  layout();
}
document.getElementById("join-and").onclick = () => setJoin("and");
document.getElementById("join-or").onclick = () => setJoin("or");
document.getElementById("reset").onclick = () => {
  FACETS.forEach(([k]) => filters[k].clear());
  path = [];
  setJoin("and");
};

function writeUrl() {
  const q = new URLSearchParams();
  for (const [key] of FACETS)
    filters[key].forEach((value) => q.append(key, value));
  if (join !== "and") q.set("join", join);
  if (LADDER[depth].key) q.set("depth", LADDER[depth].key);
  path.forEach((step) => q.append("path", step.key));
  if (shownTx && shownTx.view === viewKey()) q.set("tx", shownTx.txid);
  const query = q.toString();
  const search = query && `?${query}`;
  if (search !== location.search)
    history.replaceState(null, "", location.pathname + search + location.hash);
}

function readUrl() {
  const q = new URLSearchParams(location.search);
  const known = (key, value) =>
    payload.fingerprints.some((fp) => fp[key] === value);
  for (const [key] of FACETS) {
    q.getAll(key)
      .filter((value) => value && known(key, value))
      .forEach((value) => filters[key].add(value));
  }
  depth = Math.max(
    0,
    LADDER.findIndex((step) => step.key === q.get("depth")),
  );
  const named = q.getAll("path");
  path = LADDER.slice(1, depth)
    .filter((step) => named.includes(step.key) && filters[step.key].size === 1)
    .map((step) => ({ key: step.key, value: [...filters[step.key]][0] }));
  setJoin(q.get("join") === "or" ? "or" : "and");
  const tx = (q.get("tx") || "").toLowerCase();
  if (/^[0-9a-f]{64}$/.test(tx)) {
    document.getElementById("tx-id").value = tx;
    findTx(tx);
  }
}

const TX_ERRORS = {
  400: "Not a valid txid",
  404: "Transaction not found",
  422: "Coinbase transactions have no fingerprint",
  503: "Lookup unavailable right now",
};

// The txid whose fingerprint the view shows; writeUrl keeps it while the view is unchanged.
let shownTx = null;

function viewKey() {
  return JSON.stringify([depth, path, FACETS.map(([k]) => [...filters[k]])]);
}

/* Walks the ladder the way clicking each level would, setting the path and
   filters to the tx's facets. Stops at the first level where no transaction
   in the window shares the tx's value. Returns whether all facets matched. */
function showFingerprint(fp) {
  FACETS.forEach(([k]) => filters[k].clear());
  path = [];
  join = "and";
  document.getElementById("join-and").classList.add("on");
  document.getElementById("join-or").classList.remove("on");
  depth = 1;
  for (const step of LADDER.slice(1, -1)) {
    path.push({ key: step.key, value: fp[step.key] });
    filters[step.key].add(fp[step.key]);
    if (!payload.fingerprints.some(passes)) {
      path.pop();
      filters[step.key].clear();
      break;
    }
    depth += 1;
  }
  mode = "zoom";
  hover = null;
  layout({ animate: true });
  const exact = depth === LADDER.length - 1;
  if (exact) {
    hover = groups[0] || null;
    renderReadout();
  }
  return exact;
}

// Resolves true only when the user picks Continue; Esc and Cancel resolve false.
function confirmSend() {
  const dialog = document.getElementById("tx-confirm");
  dialog.returnValue = "";
  dialog.showModal();
  return new Promise((resolve) => {
    dialog.addEventListener(
      "close",
      () => resolve(dialog.returnValue === "continue"),
      { once: true },
    );
  });
}

async function findTx(txid) {
  const status = document.getElementById("tx-status");
  status.textContent = "";
  if (!(await confirmSend())) return;
  let res, body;
  try {
    res = await fetch(LOOKUP_URL + encodeURIComponent(txid));
    body = await res.json();
  } catch {
    status.textContent = TX_ERRORS[503];
    return;
  }
  if (!res.ok) {
    status.textContent = TX_ERRORS[res.status] || TX_ERRORS[503];
    return;
  }
  if (!showFingerprint(body.fingerprint))
    status.textContent =
      "No transactions in the collected window share this fingerprint";
  shownTx = { txid, view: viewKey() };
  writeUrl();
}

document.getElementById("tx-form").addEventListener("submit", (e) => {
  e.preventDefault();
  const txid = document.getElementById("tx-id").value.trim().toLowerCase();
  if (!/^[0-9a-f]{64}$/.test(txid)) {
    document.getElementById("tx-status").textContent = TX_ERRORS[400];
    return;
  }
  findTx(txid);
});

function turnPage(dir) {
  page = Math.max(0, Math.min(pages.length - 1, page + dir));
  hover = null;
  layout();
}
document.getElementById("page-prev").onclick = () => turnPage(-1);
document.getElementById("page-next").onclick = () => turnPage(1);

document.getElementById("mode-scale").onclick = () => {
  mode = "scale";
  layout({ animate: true });
};
document.getElementById("mode-side").onclick = () => {
  mode = "side";
  layout({ animate: true });
};

window.addEventListener("resize", () => layout());
new ResizeObserver(() => {
  const key = `${canvas.clientWidth}x${canvas.clientHeight}`;
  if (key !== sizedFor && payload) layout();
}).observe(canvas);

fetch(FINGERPRINTS_URL)
  .then((r) => r.json())
  .then((data) => {
    payload = data;
    payload.fingerprints = collapsePrints(data.fingerprints);
    total = data.total;
    unit = data.unit || "transactions";
    assignColors();
    document.getElementById("window").textContent = windowLine(data);
    renderFilters();
    // renderLabels();
    readUrl();
  });
