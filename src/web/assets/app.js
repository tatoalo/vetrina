"use strict";

const main = document.getElementById("main");
const statusBar = document.getElementById("status");
const pill = document.getElementById("pill");
const themeButton = document.getElementById("theme");
const footText = document.getElementById("foot-text");
const SVG = "http://www.w3.org/2000/svg";
const CHUNK = 96;
const REFRESH = 60000;
const nf = new Intl.NumberFormat();
const pf = new Intl.NumberFormat(undefined, { style: "percent", maximumFractionDigits: 0 });
const collator = new Intl.Collator(undefined, { numeric: true, sensitivity: "base" });
const rtf = new Intl.RelativeTimeFormat(undefined, { numeric: "auto" });
const fmt = (options) => new Intl.DateTimeFormat(undefined, options);
const F = {
  time: fmt({ hour: "2-digit", minute: "2-digit" }),
  day: fmt({ weekday: "short", day: "numeric", month: "short" }),
  dm: fmt({ day: "numeric", month: "short" }),
  full: fmt({ weekday: "short", day: "numeric", month: "short", year: "numeric", hour: "2-digit", minute: "2-digit" }),
  mon: fmt({ month: "short" }),
  narrow: fmt({ month: "narrow" }),
};
let languageNames = null;
try {
  languageNames = new Intl.DisplayNames(undefined, { type: "language" });
} catch (error) {
  languageNames = null;
}

const PROVIDERS = { TheMovieDb: ["TMDb", "s1"], Fanart: ["Fanart", "s2"], TheTVDB: ["TheTVDB", "s3"] };
const STATES = { changed: "New poster", never_changed: "Original", held: "Held", kept: "Kept by hand", failed: "Failed", no_poster: "No poster" };
const READY = { ready: "pool ready", refresh: "pool is refreshed first", lookup: "posters are looked up first", single: "only one poster" };
const ACTIONS = { pool: "Pool refreshed", rotate: "New poster", keep: "Kept", restore: "Restored", classify: "Classified", write: "Wrote", create: "Created", add: "Added to", remove: "Removed from", delete: "Deleted" };
const STATUS = { 0: "vetrina did not answer.", 400: "The request was refused.", 404: "Not found.", 500: "vetrina could not read its state.", 502: "A service vetrina depends on failed.", 503: "vetrina is unavailable right now." };
const TRIGGERS = { manual: ["by hand", "started by hand"], dashboard: ["from the dashboard", "started from the dashboard"] };
const REFUSED = {
  0: "No answer from vetrina. Check the connection and try again.",
  403: "vetrina refused the action from this page. Reload the page and try again.",
  404: "vetrina no longer knows this title. It may have left the library.",
  405: "Actions are turned off on this server.",
  502: "Jellyfin did not answer, so nothing was refreshed. Try again in a moment.",
  503: "vetrina is unavailable right now. Try again in a moment.",
};
const ICONS = {
  sun: "M12 8a4 4 0 1 0 0 8 4 4 0 0 0 0-8zM12 2v2M12 20v2M2 12h2M20 12h2M4.9 4.9l1.4 1.4M17.7 17.7l1.4 1.4M4.9 19.1l1.4-1.4M17.7 6.3l1.4-1.4",
  moon: "M20 14.5A8.5 8.5 0 0 1 9.5 4 8.5 8.5 0 1 0 20 14.5z",
  auto: "M12 3a9 9 0 1 0 0 18zM12 3a9 9 0 0 1 0 18",
  warn: "M12 3.5 2.5 20h19L12 3.5zM12 10v4.5M12 17.2v.1",
  flip: "M4 8h14l-3.5-3.5M20 16H6l3.5 3.5",
  arrow: "M5 12h14M13 6l6 6-6 6",
  back: "M19 12H5M11 6l-6 6 6 6",
  check: "M5 12.5l4.5 4.5L19 7",
  star: "M12 3.5l2.6 5.4 5.9.8-4.3 4.1 1 5.8L12 16.8l-5.2 2.8 1-5.8-4.3-4.1 5.9-.8z",
  clock: "M12 3a9 9 0 1 0 0 18 9 9 0 0 0 0-18zM12 7.5V12l3 2",
  eye: "M2 12s3.6-6.5 10-6.5S22 12 22 12s-3.6 6.5-10 6.5S2 12 2 12zM12 9.5a2.5 2.5 0 1 0 0 5 2.5 2.5 0 0 0 0-5z",
  search: "M10.5 4a6.5 6.5 0 1 0 0 13 6.5 6.5 0 0 0 0-13zM15.5 15.5 20 20",
  refresh: "M20 11a8 8 0 0 0-14.3-4.9L4 8M4 4v4h4M4 13a8 8 0 0 0 14.3 4.9L20 16M20 20v-4h-4",
  x: "M6 6l12 12M18 6 6 18",
};

const good = new Map();
const sigs = new WeakMap();
const flipped = new Set();
const opened = new Set();
const comparing = new Set();
const seenJobs = new Set();
const poolBusy = new Set();
const poolNotes = new Map();
const pools = { s: null, timer: 0, done: false, asked: false };
const sheet = { el: null, opener: null, act: "", mode: "", parts: null };
let lastPaint = null;
let viewerFrom = null;
let statusSig = "";
let skew = 0;
let overview = null;
let staleSince = null;
let generation = 0;
let lastRoute = "";
let lastLoad = 0;
let goodAt = 0;
let navigations = 0;
let wall = null;
let runLimit = 20;
let activityFilter = "";

function h(tag, props, ...kids) {
  const el = document.createElement(tag);
  if (props) {
    for (const [key, value] of Object.entries(props)) {
      if (value == null || value === false) continue;
      if (key === "class") el.className = value;
      else if (key === "text") el.textContent = value;
      else if (key === "value") el.value = value;
      else if (key === "on") for (const [type, fn] of Object.entries(value)) el.addEventListener(type, fn);
      else if (key === "vars") for (const [name, v] of Object.entries(value)) el.style.setProperty(name, String(v));
      else el.setAttribute(key, value === true ? "" : String(value));
    }
  }
  return add(el, kids);
}

function add(el, kids) {
  for (const kid of kids.flat(Infinity)) {
    if (kid == null || kid === false) continue;
    el.append(kid instanceof Node ? kid : String(kid));
  }
  return el;
}

function icon(name) {
  const svg = document.createElementNS(SVG, "svg");
  svg.setAttribute("viewBox", "0 0 24 24");
  svg.setAttribute("aria-hidden", "true");
  svg.setAttribute("class", "ic");
  const path = document.createElementNS(SVG, "path");
  path.setAttribute("d", ICONS[name]);
  svg.append(path);
  return svg;
}

function span(secs) {
  if (secs < 5400) return Math.round(secs / 60) + " min";
  if (secs < 172800) return Math.round(secs / 3600) + " h";
  return Math.round(secs / 86400) + " days";
}

function plural(n, one, many) {
  return nf.format(n) + " " + (n === 1 ? one : many);
}

function day(text) {
  const [y, m, d] = String(text).split("-").map(Number);
  return new Date(y, m - 1, d);
}

function now() {
  return Date.now() + skew;
}

function midnight(t) {
  const d = new Date(t);
  return new Date(d.getFullYear(), d.getMonth(), d.getDate()).getTime();
}

function dayGap(t) {
  return Math.round((midnight(t) - midnight(now())) / 864e5);
}

function rel(t) {
  const s = (t - now()) / 1000;
  const a = Math.abs(s);
  if (a < 45) return "just now";
  if (a < 3600) return rtf.format(Math.round(s / 60), "minute");
  if (a < 72000) return rtf.format(Math.round(s / 3600), "hour");
  return rtf.format(dayGap(t), "day");
}

function when(t) {
  const d = new Date(t);
  const gap = dayGap(t);
  const at = F.time.format(d);
  if (t > now() && t - now() < 18 * 36e5 && d.getHours() < 6) return "tonight " + at;
  if (gap === 0) return "today " + at;
  if (gap === 1) return "tomorrow " + at;
  if (gap === -1) return "yesterday " + at;
  return F.day.format(d) + " " + at;
}

function dayWord(text) {
  const t = day(text).getTime();
  const gap = dayGap(t);
  if (gap === 0) return "today";
  if (gap === 1) return "tomorrow";
  return F.day.format(new Date(t));
}

const TIMES = { rel, when, both: (t) => when(t) + " · " + rel(t) };

function stamp(iso, kind) {
  const t = Date.parse(iso);
  if (Number.isNaN(t)) return h("span", null, "unknown time");
  return h("time", { datetime: iso, "data-t": kind || "rel", title: F.full.format(new Date(t)) }, TIMES[kind || "rel"](t));
}

function tick() {
  for (const el of document.querySelectorAll("time[data-t]")) {
    const t = Date.parse(el.getAttribute("datetime"));
    const text = TIMES[el.dataset.t](t);
    if (el.textContent !== text) el.textContent = text;
  }
}

function language(code) {
  if (code == null || code === "unknown") return "Unknown";
  if (code === "") return "Textless";
  if (code === "original") return "Original";
  if (code === "by hand") return "By hand";
  try {
    const name = languageNames && languageNames.of(code);
    return name ? name.charAt(0).toLocaleUpperCase() + name.slice(1) : code;
  } catch (error) {
    return code;
  }
}

function provider(name) {
  if (!name) return "Unknown source";
  if (PROVIDERS[name]) return PROVIDERS[name][0];
  if (name === "original") return "Original";
  if (name === "by hand") return "By hand";
  if (name === "unknown") return "Unknown";
  return name;
}

function describe(p) {
  if (!p) return "";
  const parts = [provider(p.provider)];
  if (p.language != null && p.language !== "unknown") parts.push(language(p.language));
  return parts.join(" · ");
}

function size(p) {
  return p && p.width && p.height ? nf.format(p.width) + " × " + nf.format(p.height) : "";
}

function megabytes(bytes) {
  return (bytes / 1048576).toLocaleString(undefined, { maximumFractionDigits: bytes < 10485760 ? 1 : 0 }) + " MB";
}

function jobName(name) {
  return String(name).split(".").map((part, i) => (i ? part : part.charAt(0).toUpperCase() + part.slice(1))).join(" · ");
}

function label(t) {
  return t.name || "Unknown title";
}

function titled(t) {
  return label(t) + (t.year ? " (" + t.year + ")" : "");
}

class Fault extends Error {
  constructor(status, message) {
    super(message);
    this.status = status;
  }
}

async function get(path) {
  let res;
  try {
    res = await fetch(path, { cache: "no-store", headers: { accept: "application/json" } });
  } catch (error) {
    throw new Fault(0, "No answer: check the connection to this server.");
  }
  let body = null;
  try {
    body = await res.json();
  } catch (error) {
    body = null;
  }
  if (!res.ok) {
    const text = body && typeof body.error === "string" ? body.error : res.statusText || "request failed";
    throw new Fault(res.status, text);
  }
  if (body == null || typeof body !== "object") throw new Fault(res.status, "The answer was not JSON.");
  return body;
}

async function post(path) {
  let res;
  try {
    res = await fetch(path, { method: "POST", cache: "no-store", headers: { accept: "application/json", "X-Vetrina-Action": "1" } });
  } catch (error) {
    throw new Fault(0, "");
  }
  let body = null;
  try {
    body = await res.json();
  } catch (error) {
    body = null;
  }
  if (!res.ok) {
    const fault = new Fault(res.status, body && typeof body.error === "string" ? body.error : "");
    fault.busy = body && typeof body.busy === "string" ? body.busy : "";
    throw fault;
  }
  return body || {};
}

function refusal(e) {
  if (e.status === 409) return "A job is running" + (e.busy ? ": " + jobName(e.busy) : "") + ". Try again when it is done.";
  return REFUSED[e.status] || "The refresh failed (error " + e.status + ")" + (e.message ? ": " + e.message : ".");
}

async function fetchAll(paths) {
  const out = {};
  await Promise.all(Object.entries(paths).map(async ([key, path]) => {
    try {
      const v = await get(path);
      good.set(path, v);
      out[key] = { v };
    } catch (e) {
      const old = good.get(path);
      out[key] = old && e.status !== 404 ? { v: old, stale: e } : { e };
    }
  }));
  return out;
}

function src(id, w, tag) {
  return "img/poster/" + encodeURIComponent(id) + "?w=" + w + (tag ? "&tag=" + encodeURIComponent(tag) : "");
}

function broken(event) {
  const img = event.currentTarget;
  const box = img.parentNode;
  img.remove();
  if (!box) return;
  box.classList.add("gone");
  if (img.alt) box.append(h("span", { class: "gone-t" }, "No picture"));
}

function picture(attrs, onError) {
  const img = h("img", Object.assign({ loading: "lazy", decoding: "async", width: "320", height: "480" }, attrs));
  img.addEventListener("error", onError || broken);
  return img;
}

function sized(id, tag, sizes) {
  return { sizes, srcset: [160, 320, 640].map((w) => src(id, w, tag) + " " + w + "w").join(", "), src: src(id, 320, tag) };
}

function art(id, tag, name, sizes, cls, fallback) {
  const box = h("div", { class: "print" + (cls ? " " + cls : "") });
  box.append(picture(Object.assign({ alt: name }, sized(id, tag, sizes || "120px")), fallback ? () => box.replaceWith(fallback()) : null));
  return box;
}

function collage(list, name, cls) {
  const picks = (list || []).slice(0, 4);
  if (!picks.length) return h("div", { class: "print tile" + (cls ? " " + cls : "") }, h("span", { class: "tp" }, name), h("span", { class: "tl" }, "no picture"));
  return h("div", { class: "print collage" + (cls ? " " + cls : ""), role: "img", "aria-label": name }, picks.map((m) => picture(Object.assign({ alt: "" }, sized(m.id, m.tag, "(min-width: 900px) 140px, 30vw")), (event) => event.currentTarget.replaceWith(h("span")))));
}

function remote(p, name, cls, large) {
  if (!p || !p.key) return tile(p, name, cls);
  const box = h("div", { class: "print" + (cls ? " " + cls : "") });
  const attrs = { alt: name, src: "img/remote/" + encodeURIComponent(p.key) + (large ? "?full=1" : "") };
  if (large) attrs.loading = "eager";
  box.append(picture(attrs, () => box.replaceWith(tile(p, name, cls))));
  return box;
}

function tile(p, name, cls) {
  return h("div", { class: "print tile" + (cls ? " " + cls : ""), role: "img", "aria-label": name + (p ? ": " + describe(p) : "") },
    h("span", { class: "tp", "aria-hidden": "true" }, p ? provider(p.provider) : "Unknown"),
    p && p.language != null ? h("span", { class: "tl", "aria-hidden": "true" }, language(p.language)) : null,
    size(p) ? h("span", { class: "tz", "aria-hidden": "true" }, size(p)) : null);
}

function zoom(p, label, inner) {
  if (!p || !p.key) return inner;
  const a = h("a", { class: "zoom", href: "img/remote/" + encodeURIComponent(p.key) + "?full=1", "aria-label": "Full size: " + label }, inner);
  a.addEventListener("click", (event) => {
    if (event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
    event.preventDefault();
    showFull(p, label, a);
  });
  return a;
}

function showFull(p, label, opener) {
  let el = document.getElementById("viewer");
  if (!el) {
    el = h("dialog", { id: "viewer", class: "viewer" });
    el.addEventListener("click", (event) => {
      if (event.target === el || event.target.tagName === "FIGURE") el.close();
    });
    el.addEventListener("close", () => {
      el.replaceChildren();
      if (viewerFrom && viewerFrom.isConnected) viewerFrom.focus();
    });
    document.body.append(el);
  }
  viewerFrom = opener;
  el.setAttribute("aria-label", label);
  const fig = h("figure", { class: "wait" });
  const img = h("img", { alt: label, decoding: "async", src: "img/remote/" + encodeURIComponent(p.key) + "?full=1" });
  img.addEventListener("load", () => fig.classList.remove("wait"));
  img.addEventListener("error", () => {
    fig.classList.remove("wait");
    img.replaceWith(h("p", { class: "vfail" }, "The full-size poster could not be loaded."));
  });
  fig.append(img, h("figcaption", null, [describe(p), size(p)].filter(Boolean).join(" · ")));
  const shut = h("button", { type: "button", class: "vclose", "aria-label": "Close" }, icon("x"));
  shut.addEventListener("click", () => el.close());
  el.replaceChildren(shut, fig);
  if (!el.open) el.showModal();
  shut.focus();
}

function original(id, name) {
  return h("div", { class: "print" }, picture({ alt: "Saved original of " + name, loading: "eager", src: "img/original/" + encodeURIComponent(id) }));
}

function before(replaced, id, name) {
  if (replaced === "original") return original(id, name);
  return remote(replaced, "Earlier poster of " + name);
}

function was(replaced) {
  if (replaced === "original") return "was the original";
  if (replaced && typeof replaced === "object") return "was " + describe(replaced);
  return null;
}

function badge(state) {
  return h("span", { class: "st st-" + state }, h("i", { "aria-hidden": "true" }), STATES[state] || state);
}

function chip(text, cls, ic) {
  return h("span", { class: "chip" + (cls ? " " + cls : "") }, ic ? icon(ic) : null, text);
}

function failure(title, e) {
  return h("div", { class: "fault", role: "alert" }, icon("warn"), h("div", null,
    h("strong", null, title),
    h("p", null, (STATUS[e.status] || "Error " + e.status + ".") + " ", h("code", null, e.message))));
}

function blank(text, sub) {
  return h("div", { class: "blank" }, h("p", { text }), sub ? h("p", { class: "sub" }, sub) : null);
}

function note(text, cls) {
  return h("p", { class: "note" + (cls ? " " + cls : ""), text });
}

function block(key, sig, cls, title, meta, body, tools) {
  return {
    key,
    sig: JSON.stringify(sig),
    build() {
      const id = "h-" + key;
      const head = [h("h2", { id }, title), meta ? h("p", { class: "meta" }, meta()) : null];
      const extra = tools ? tools() : null;
      return h("section", { class: "card " + (cls || ""), "aria-labelledby": id },
        extra ? h("div", { class: "sh tools" }, h("div", null, head), extra) : h("div", { class: "sh" }, head),
        body());
    },
  };
}

function failed(key, title, res, cls) {
  return block(key, ["e", res.e.status, res.e.message], cls, title, null, () => failure("Could not load " + title.toLowerCase(), res.e));
}

function paint(root, list) {
  const old = new Map();
  for (const n of root.children) if (n.dataset.key) old.set(n.dataset.key, n);
  const keep = new Set();
  let i = 0;
  for (const s of list) {
    if (!s) continue;
    let n = old.get(s.key);
    if (!n || sigs.get(n) !== s.sig) {
      const fresh = s.build();
      fresh.dataset.key = s.key;
      sigs.set(fresh, s.sig);
      const held = n && n.contains(document.activeElement) ? document.activeElement.dataset.act : "";
      if (n) n.replaceWith(fresh);
      n = fresh;
      const again = held && fresh.querySelector("[data-act='" + held + "']");
      if (again) again.focus();
    }
    keep.add(n);
    const at = root.children[i];
    if (at !== n) root.insertBefore(n, at || null);
    i += 1;
  }
  for (const n of [...root.children]) if (!keep.has(n)) n.remove();
  tick();
}

function details(key, summary, body, open) {
  const el = h("details", { "data-k": key }, h("summary", null, summary), body);
  el.open = opened.has(key) || (open && !opened.has("-" + key));
  el.addEventListener("toggle", () => {
    opened.delete(el.open ? "-" + key : key);
    opened.add(el.open ? key : "-" + key);
  });
  return el;
}

function jellyfinBanner(j) {
  if (!j || j.reachable) return null;
  return block("jf", ["jf", j.error], "wide warnbox", "Jellyfin is unreachable", null, () => h("div", null,
    h("p", null, "Names, posters, the due list and the forecast need Jellyfin, so they are missing until it answers again. What vetrina recorded is still shown."),
    h("p", null, h("code", null, j.error || "no detail"))));
}

function renderStatus() {
  const o = overview;
  const kids = [];
  const sig = JSON.stringify([o && (o.v ? [o.v.dry_run, o.v.jellyfin, o.v.heartbeat_secs > 180, o.v.heartbeat_secs == null, o.v.jobs, o.v.version, o.v.timezone, o.v.actions] : o.e.message), staleSince]);
  if (sig === statusSig) return;
  statusSig = sig;
  if (!o) {
    statusBar.replaceChildren(chip("Connecting…", "quiet", "clock"));
    return;
  }
  if (o.v) {
    const v = o.v;
    kids.push(v.dry_run ? chip("Dry run: nothing is written", "warn", "eye") : h("span", { class: "chip" }, h("i", { class: "dot", "aria-hidden": "true" }), "Live"));
    if (v.jellyfin && v.jellyfin.reachable) {
      kids.push(h("span", { class: "chip", title: v.jellyfin.server || "" }, "Jellyfin " + (v.jellyfin.version || "")));
    } else {
      kids.push(chip("Jellyfin unreachable", "crit", "warn"));
    }
    if (v.heartbeat_secs == null || v.heartbeat_secs > 180) {
      kids.push(chip(v.heartbeat_secs == null ? "Scheduler heartbeat missing" : "Scheduler silent for " + span(v.heartbeat_secs), "crit", "warn"));
    }
    const next = (v.jobs || []).filter((j) => j.enabled && j.next_run).sort((a, b) => Date.parse(a.next_run) - Date.parse(b.next_run))[0];
    if (next) {
      kids.push(h("span", { class: "chip" }, icon("clock"), h("span", null, "Next: " + jobName(next.name) + ", ", stamp(next.next_run, "both"))));
    }
  } else {
    kids.push(chip("vetrina: " + (STATUS[o.e.status] || "error") + " " + o.e.message, "crit", "warn"));
  }
  if (staleSince) kids.push(chip("Refresh failed, showing data from " + F.time.format(new Date(staleSince)), "warn", "warn"));
  statusBar.replaceChildren(...kids);
  footText.textContent = o.v ? "vetrina " + o.v.version + " · server time zone " + o.v.timezone + " · times shown in yours" + (o.v.actions ? "" : " · read-only") : "vetrina";
}

function canAct() {
  return Boolean(overview && overview.v && overview.v.actions);
}

function stat(num, lbl, sub, href, cls) {
  return h(href ? "a" : "div", { class: "tile-s" + (cls ? " " + cls : ""), href }, h("p", { class: cls ? "big" : "num" }, num), h("p", { class: "lbl" }, lbl), sub ? h("p", { class: "sub" }, sub) : null);
}

function meter(v, text) {
  return h("div", { class: "meter", role: "img", "aria-label": text }, h("span", { vars: { "--v": v } }));
}

function heroTile(p) {
  if (!p.enabled) return stat("Off", "the posters module is turned off", null, null, "headline");
  const total = p.titles;
  const el = stat([nf.format(p.changed), total != null ? h("span", { class: "of" }, " of " + nf.format(total)) : null], "titles wearing a new poster",
    plural(p.never_changed, "title still on its original", "titles still on their original") + " · " + plural(p.originals.count, "original", "originals") + " saved (" + megabytes(p.originals.bytes) + ")",
    "#/wall?state=changed", "headline");
  el.insertBefore(total ? meter(p.changed / total, pf.format(p.changed / total) + " of the library wears a new poster") : note("Library size unknown while Jellyfin is unreachable"), el.lastChild);
  return el;
}

function tonightTile(v) {
  const night = v.forecast && v.forecast[0];
  if (!v.posters.enabled || !night) return stat("—", v.posters.enabled ? "next run unknown while Jellyfin is unreachable" : "no poster changes: the module is off");
  return stat(nf.format(night.changes), (night.changes === 1 ? "poster " : "posters ") + (v.dry_run ? "would change " : "change ") + when(Date.parse(night.run)).replace(/^(tonight|today|tomorrow) /, "$1 at "),
    night.waiting ? plural(night.waiting, "more title waits", "more titles wait") + " for a later night" : "limit " + v.posters.max_per_run + " a night", "#/wall?sort=due");
}

function seasonTile(res) {
  if (!res.v) return stat("—", "seasons could not be read");
  const s = res.v;
  if (!s.enabled) return stat("Off", "seasons are turned off");
  const on = s.seasons.find((x) => x.active);
  const next = s.seasons.filter((x) => x.occurrence && x.occurrence.opens_in != null).sort((a, b) => a.occurrence.opens_in - b.occurrence.opens_in)[0];
  const pick = on || next;
  if (!pick) return stat("None", "no season is on");
  const c = pick.collection;
  const sub = !on ? "no season is on today" : c && c.members ? plural(c.members.length, "title", "titles") + " in the collection" : c ? "collection members unknown" : "no collection yet";
  return stat(pick.name, seasonState(pick).replace(" · ", ", "), sub, "#/season/" + encodeURIComponent(pick.key));
}

function shelfTile(res, v) {
  if (!res.v) return stat("—", "shelves could not be read");
  const c = res.v;
  if (!c.enabled || !c.shelves_enabled) return stat("Off", "the curator's shelves are off");
  const count = c.shelves.reduce((sum, x) => sum + (x.members ? x.members.length : 0), 0);
  const job = v.jobs.find((j) => j.name === "curator.shelves");
  return stat(plural(c.shelves.length, "shelf", "shelves"), "this week" + (count ? ", " + plural(count, "title", "titles") : ""), job && job.next_run ? ["new shelves ", stamp(job.next_run, "when")] : null);
}

function flipCard(r) {
  const name = label(r);
  const after = r.state === "changed" ? art(r.id, r.tag, name, "(min-width: 900px) 150px, 30vw") : remote(r.poster, name);
  const front = h("a", { class: "face front", href: "#/title/" + encodeURIComponent(r.id), "aria-label": titled(r) }, after);
  const back = h("div", { class: "face back", inert: true });
  const flip = h("div", { class: "flip" }, front, back);
  const card = h("li", { class: "pc" }, flip);
  if (r.replaced) {
    const button = h("button", { type: "button", class: "flipbtn", "aria-pressed": "false", "aria-label": "Show the poster " + name + " had before" }, icon("flip"), h("span", null, "Before"));
    const set = (on) => {
      if (on && !back.firstChild) back.append(before(r.replaced, r.id, name), h("span", { class: "was-tag" }, "before"));
      flip.classList.toggle("on", on);
      front.inert = on;
      back.inert = !on;
      button.setAttribute("aria-pressed", String(on));
      button.lastChild.textContent = on ? "After" : "Before";
      if (on) flipped.add(r.id);
      else flipped.delete(r.id);
    };
    button.addEventListener("click", () => set(button.getAttribute("aria-pressed") !== "true"));
    card.append(button);
    if (flipped.has(r.id)) set(true);
  }
  add(card, [
    h("a", { class: "nm", href: "#/title/" + encodeURIComponent(r.id) }, name),
    h("p", { class: "sub" }, describe(r.poster)),
    was(r.replaced) ? h("p", { class: "sub dim" }, was(r.replaced)) : null,
  ]);
  return card;
}

function changedSection(v) {
  const p = v.posters;
  const list = v.recent || [];
  return block("changed", ["c", p.enabled, list, v.jobs.find((j) => j.name === "posters")], "wide window", "Just changed",
    list.length ? () => ["latest ", stamp(list[0].at, "when")] : null,
    () => {
      if (!p.enabled) return blank("The posters module is off.", "Nothing rotates until it is turned on again.");
      if (!list.length) {
        const job = v.jobs.find((j) => j.name === "posters");
        return blank("No poster has been changed yet.", job && job.next_run ? "The next posters run is " + when(Date.parse(job.next_run)) + "." : null);
      }
      return h("div", null,
        h("ol", { class: "prints changed" }, list.slice(0, 12).map(flipCard)),
        h("p", { class: "more" }, h("a", { href: "#/wall?sort=changed" }, "Every changed title on the wall"), icon("arrow")));
    });
}

function nextCard(t) {
  const name = label(t);
  const n = t.next_try;
  const big = n && n.key ? remote(n, "Planned poster for " + name) : art(t.id, t.tag, name, "(min-width: 900px) 130px, 30vw");
  return h("li", { class: "pc" },
    h("a", { class: "stack", href: "#/title/" + encodeURIComponent(t.id), "aria-label": titled(t) + (n ? ", next poster " + describe(n) : "") },
      big,
      n && n.key ? art(t.id, t.tag, "Poster now on " + name, "64px", "pin") : null,
      n && n.key ? h("span", { class: "pin-tag" }, "now") : null),
    h("a", { class: "nm", href: "#/title/" + encodeURIComponent(t.id) }, name),
    h("p", { class: "sub" }, n ? "next: " + describe(n) : READY[t.pool] || t.pool));
}

function nextSection(v) {
  const due = v.due;
  return block("next", ["n", v.posters.enabled, due, v.jellyfin.reachable, v.dry_run], "wide window", "Up next",
    due ? () => [plural(due.titles.length, "title", "titles") + " · ", stamp(due.run, "when")] : null,
    () => {
      if (!v.posters.enabled) return blank("The posters module is off.");
      if (!due) return blank("The due list needs Jellyfin.", "It comes back once Jellyfin answers.");
      if (!due.titles.length) return blank("Nothing is due at the next run.", "Every title is inside its " + v.posters.cooldown_days + "-day cooldown or held.");
      const hidden = Math.max(0, due.titles.length - 16);
      return h("div", null,
        h("ol", { class: "prints rail", tabindex: "0", "aria-label": "Titles due at the next run" }, due.titles.map(nextCard)),
        h("p", { class: "more" }, v.dry_run ? "Dry run: these would change. " : "", hidden ? h("span", { class: "wideonly" }, hidden + " more on the wall. ") : null, h("a", { href: "#/wall?sort=due" }, "Everything due, soonest first"), icon("arrow")));
    });
}

function forecastChart(nights, limit, dry) {
  const top = Math.max(limit || 0, ...nights.map((n) => n.changes), 1);
  const tip = h("div", { class: "tip", "aria-hidden": "true", hidden: true });
  const cols = h("ol", { class: "cols" });
  const days = h("ol", { class: "days", "aria-hidden": "true" });
  let pinned = -1;
  const show = (i) => {
    const n = nights[i];
    const t = Date.parse(n.run);
    tip.replaceChildren();
    add(tip, [
      h("strong", null, plural(n.changes, "poster", "posters")),
      h("span", null, F.day.format(new Date(t)) + " · " + F.time.format(new Date(t))),
      n.waiting ? h("span", null, plural(n.waiting, "title waits", "titles wait")) : null]);
    tip.style.setProperty("--x", (i + 0.5) / nights.length);
    tip.hidden = false;
  };
  const hide = () => {
    if (pinned < 0) tip.hidden = true;
  };
  nights.forEach((n, i) => {
    const d = day(n.date);
    const text = F.day.format(d) + ": " + plural(n.changes, "poster", "posters") + (dry ? " would change" : " change") + (n.waiting ? ", " + plural(n.waiting, "title waits", "titles wait") + " for a later night" : "");
    const button = h("button", { type: "button", class: "col", "aria-label": text, vars: { "--v": n.changes / top } }, h("span", { class: n.changes ? "bar" : "bar zero" }));
    button.addEventListener("pointerenter", () => show(i));
    button.addEventListener("pointerleave", hide);
    button.addEventListener("focus", () => show(i));
    button.addEventListener("blur", () => {
      pinned = -1;
      hide();
    });
    button.addEventListener("click", () => {
      pinned = pinned === i ? -1 : i;
      if (pinned < 0) tip.hidden = true;
      else show(i);
    });
    cols.append(h("li", null, button));
    days.append(h("li", { class: i === 0 ? "first" : "" }, String(d.getDate()), i === 0 || d.getDate() === 1 ? h("small", null, F.mon.format(d)) : null));
  });
  const plot = h("div", { class: "plot" }, cols, limit ? h("div", { class: "limit", vars: { "--y": limit / top } }, h("span", null, "limit " + limit + " a night")) : null, tip);
  const rows = nights.map((n) => h("tr", null, h("th", { scope: "row" }, F.day.format(day(n.date))), h("td", null, nf.format(n.changes)), h("td", null, nf.format(n.waiting))));
  return h("figure", { class: "chart" }, plot, days,
    details("forecast-table", "Table", h("table", null,
      h("thead", null, h("tr", null, h("th", { scope: "col" }, "Night"), h("th", { scope: "col" }, "Changes"), h("th", { scope: "col" }, "Waiting"))),
      h("tbody", null, rows))));
}

function forecastSection(v) {
  const nights = v.forecast;
  return block("forecast", ["f", nights, v.posters.max_per_run, v.posters.enabled, v.dry_run], "", "Next two weeks",
    () => "changes per night",
    () => {
      if (!v.posters.enabled) return blank("The posters module is off.");
      if (!nights) return blank("The forecast needs Jellyfin.", "It comes back once Jellyfin answers.");
      if (!nights.length) return blank("No posters run is scheduled in the next two weeks.");
      const total = nights.reduce((sum, n) => sum + n.changes, 0);
      const quiet = nights.filter((n) => !n.changes).length;
      return h("div", null, forecastChart(nights, v.posters.max_per_run, v.dry_run),
        note(plural(total, "change", "changes") + " over " + plural(nights.length, "night", "nights") + (quiet ? ", " + plural(quiet, "quiet night", "quiet nights") + " while titles sit out their " + v.posters.cooldown_days + "-day cooldown" : "") + "."));
    });
}

function yearScale(today) {
  const y = day(today).getFullYear();
  const start = new Date(y, 0, 1).getTime();
  const len = Math.round((new Date(y + 1, 0, 1).getTime() - start) / 864e5);
  const at = (text) => Math.round((day(text).getTime() - start) / 864e5) / len;
  return { y, len, at };
}

function seasonState(s) {
  const o = s.occurrence;
  if (s.active && o) return "on now · day " + o.day + " of " + o.days;
  if (s.active) return "on now";
  if (o && o.opens_in != null) return "opens " + rtf.format(o.opens_in, "day");
  return s.window ? "not this year" : "no window";
}

function track(s, scale, today) {
  return h("span", { class: "track" },
    (s.spans || []).map((sp) => h("span", { class: "span" + (s.active ? " on" : ""), vars: { "--a": scale.at(sp.from), "--b": scale.at(sp.until) - scale.at(sp.from) + 1 / scale.len } })),
    h("span", { class: "today", vars: { "--x": scale.at(today) + 0.5 / scale.len } }));
}

function months(scale) {
  const out = [];
  for (let m = 0; m < 12; m += 1) {
    const d = new Date(scale.y, m, 1);
    out.push(h("span", { vars: { "--x": scale.at(scale.y + "-" + String(m + 1).padStart(2, "0") + "-01") } }, F.narrow.format(d)));
  }
  return h("div", { class: "lane months", "aria-hidden": "true" }, h("span", { class: "ln" }), h("span", { class: "track bare" }, out));
}

function ribbon(seasons, today, linked) {
  const scale = yearScale(today);
  const rank = (s) => (s.active ? -1 : s.occurrence && s.occurrence.opens_in != null ? s.occurrence.opens_in : 1e4);
  const order = seasons.slice().sort((a, b) => rank(a) - rank(b));
  return h("div", { class: "ribbon" }, months(scale),
    h("ul", { class: "lanes" }, order.map((s) => {
      const inner = [h("span", { class: "ln" }, s.name), h("span", { class: "ls" + (s.active ? " live" : "") }, seasonState(s)), track(s, scale, today)];
      return h("li", null, linked ? h("a", { class: "lane", href: "#/season/" + encodeURIComponent(s.key) }, inner) : h("div", { class: "lane" }, inner));
    })));
}

function seasonsSection(res) {
  if (res.e) return failed("seasons", "Seasons", res);
  const s = res.v;
  return block("seasons", ["s", s], "", "Seasons", () => "today " + F.dm.format(day(s.today)), () => {
    if (!s.enabled) return blank("Seasons are turned off.", "No seasonal collection is kept.");
    if (!s.seasons.length) return blank("No seasons are configured.");
    return ribbon(s.seasons, s.today, true);
  });
}

function stackBar(caption, counts, unit) {
  const order = Object.keys(PROVIDERS);
  const entries = Object.entries(counts || {}).filter(([, n]) => n > 0).sort((a, b) => {
    const ia = order.indexOf(a[0]);
    const ib = order.indexOf(b[0]);
    return (ia < 0 ? 9 : ia) - (ib < 0 ? 9 : ib) || b[1] - a[1];
  });
  const total = entries.reduce((sum, [, n]) => sum + n, 0);
  const cls = (name) => (PROVIDERS[name] ? PROVIDERS[name][1] : "sx");
  const spoken = entries.map(([name, n]) => provider(name) + " " + nf.format(n)).join(", ");
  return h("div", { class: "mix" },
    h("p", { class: "mixhead" }, h("span", null, caption), h("span", { class: "dim" }, plural(total, unit, unit + "s"))),
    total ? h("div", { class: "sbar", role: "img", "aria-label": caption + ": " + spoken },
      entries.map(([name, n]) => h("span", { class: "seg " + cls(name), title: provider(name) + ": " + nf.format(n) + " (" + pf.format(n / total) + ")", vars: { "--w": n / total } }))) : note("none yet"),
    h("ul", { class: "legend" }, entries.map(([name, n]) => h("li", null, h("i", { class: "key " + cls(name), "aria-hidden": "true" }), provider(name) + " ", h("strong", null, nf.format(n))))));
}

function languageBars(counts) {
  const entries = Object.entries(counts || {}).filter(([, n]) => n > 0).sort((a, b) => b[1] - a[1]);
  const total = entries.reduce((sum, [, n]) => sum + n, 0);
  if (!total) return note("No posters in the pools yet.");
  return h("table", { class: "hbars" },
    h("caption", { class: "vh" }, "Languages of the posters waiting in the pools"),
    h("tbody", null, entries.map(([code, n]) => h("tr", null,
      h("th", { scope: "row" }, language(code)),
      h("td", { class: "hb" }, h("span", { class: "hbar", vars: { "--v": n / total } })),
      h("td", { class: "val", title: nf.format(n) + " posters" }, pf.format(n / total))))));
}

function sourcesSection(v) {
  const shown = Object.assign({}, v.mix.on_display.providers);
  const originals = shown.original || 0;
  delete shown.original;
  const s = pools.s;
  const running = Boolean(s && s.running);
  return block("sources", ["m", v.mix, v.posters.languages, v.actions, running, s && s.finished, v.posters.titles], "", "Where posters come from", null, () => h("div", null,
    stackBar("On display now", shown, "poster"),
    originals ? note(plural(originals, "title still wears", "titles still wear") + " the poster it came with.") : null,
    stackBar("Waiting in the pools", v.mix.pools.providers, "poster"),
    v.mix.aside ? h("p", { class: "note" }, h("strong", null, nf.format(v.mix.aside)), " " + (v.mix.aside === 1 ? "look-alike" : "look-alikes") + " set aside: copies of posters already in the pools.") : null,
    h("h3", { class: "sub-h" }, "Languages in the pools"),
    languageBars(v.mix.pools.languages),
    v.posters.languages && v.posters.languages.length ? note("Preferred, in order: " + v.posters.languages.map(language).join(", ")) : null,
    v.actions ? h("div", { class: "acts-row" },
      running
        ? h("button", { type: "button", class: "btn", "data-act": "pools", on: { click: (event) => openProgress(event.currentTarget) } }, icon("refresh"), "Refreshing pools: show progress")
        : h("button", { type: "button", class: "btn", "data-act": "pools", on: { click: (event) => askAll(event.currentTarget, v) } }, icon("refresh"), "Refresh every pool"),
      s && s.finished && !running ? h("span", { class: "dim" }, "Last full refresh ", stamp(s.finished)) : null) : null));
}

function fan(members) {
  return h("span", { class: "fan", "aria-hidden": "true" }, (members || []).slice(0, 4).map((m) => art(m.id, m.tag, "", "48px", "fanp")));
}

function shelfThumb(s) {
  return s.tag ? art(s.id, s.tag, "", "48px", "cover", () => fan(s.members)) : fan(s.members);
}

function shelvesSection(res) {
  if (res.e) return failed("shelves", "This week's shelves", res);
  const c = res.v;
  return block("shelves", ["sh", c], "", "This week's shelves", c.enabled ? () => c.model : null, () => {
    if (!c.enabled) return blank("The curator is turned off.");
    const kids = [];
    if (!c.shelves_enabled) kids.push(blank("Shelves are turned off.", "Titles are still classified for seasons."));
    else if (!c.shelves.length) kids.push(blank("No shelves this week.", "The curator builds " + plural(c.shelf_count, "shelf", "shelves") + " at its next run."));
    else {
      kids.push(h("ul", { class: "rows" }, c.shelves.map((s) => h("li", null,
        h("a", { class: "row", href: "#/shelf/" + encodeURIComponent(s.id) },
          shelfThumb(s),
          h("span", { class: "rname" }, s.name || "Unnamed shelf"),
          h("span", { class: "rnum" }, s.members ? nf.format(s.members.length) : "?"))))));
    }
    const k = c.classification;
    if (k) kids.push(note((k.titles != null ? nf.format(k.classified) + " of " + plural(k.titles, "title", "titles") + " classified" : "Classified") + " by " + k.model + ", " + when(Date.parse(k.generated_at)) + (k.pending ? " · " + nf.format(k.pending) + " pending" : "")));
    if (c.past && c.past.length) kids.push(h("p", { class: "note" }, h("span", { class: "dim" }, "Earlier: "), c.past.slice(-6).reverse().join(" · ")));
    return h("div", null, kids);
  });
}

function cadence(job) {
  if (!job.schedule) return "manual only";
  const parts = job.schedule.trim().split(/\s+/);
  const at = job.next_run ? F.time.format(new Date(Date.parse(job.next_run))) : parts[1] + ":" + parts[0].padStart(2, "0");
  if (parts.length === 5 && parts[2] === "*" && parts[3] === "*") {
    if (parts[4] === "*") return "daily at " + at;
    if (/^[0-6]$/.test(parts[4]) && job.next_run) return "weekly, " + new Date(Date.parse(job.next_run)).toLocaleDateString(undefined, { weekday: "long" }) + " at " + at;
  }
  return job.schedule;
}

function outcome(run) {
  const errors = Array.isArray(run.errors) ? run.errors.length + (run.errors_cut || 0) : run.errors;
  if (errors) return h("span", { class: "res crit" }, icon("warn"), plural(errors, "error", "errors"));
  if (run.changed) return h("span", { class: "res" }, plural(run.changed, "change", "changes") + (run.dry_run ? " planned" : ""));
  return h("span", { class: "res dim" }, "no change");
}

function scheduleSection(v) {
  return block("jobs", ["j", v.jobs], "", "Schedule", null, () => h("ul", { class: "rows jobs" }, v.jobs.map((j) => h("li", { class: "job" + (j.enabled ? "" : " off") },
    h("span", { class: "jline" },
      h("span", { class: "jn" }, jobName(j.name)),
      h("span", { class: "jc" }, j.enabled ? cadence(j) : "turned off")),
    h("span", { class: "jline" },
      h("span", { class: "jx" }, j.enabled && j.next_run ? ["next ", stamp(j.next_run, "when")] : "no next run"),
      h("span", { class: "jl" }, j.last_run ? ["last ", stamp(j.last_run.started), " · ", outcome(j.last_run)] : h("span", { class: "dim" }, "no run recorded")))))));
}

function triggerTag(trigger) {
  return TRIGGERS[trigger] ? h("span", { class: "tag" }, TRIGGERS[trigger][0]) : null;
}

function runRow(run) {
  seenJobs.add(run.job);
  return h("li", null, h("a", { class: "row run", href: "#/activity" },
    h("span", { class: "rt" }, stamp(run.started, "when")),
    h("span", { class: "rname" }, h("span", { class: "rj" }, jobName(run.job)), run.dry_run ? h("span", { class: "tag" }, "dry run") : null, triggerTag(run.trigger)),
    outcome(run)));
}

function runsSection(res, v) {
  if (res.e) return failed("runs", "Recent runs", res);
  const a = res.v;
  return block("runs", ["r", a], "", "Recent runs", a.total ? () => plural(a.total, "run", "runs") + " recorded" : null, () => {
    if (!a.runs.length) {
      const next = v && v.jobs.filter((j) => j.enabled && j.next_run).sort((x, y) => Date.parse(x.next_run) - Date.parse(y.next_run))[0];
      return blank("No runs recorded yet.", "The journal starts with this release." + (next ? " The first entry lands " + when(Date.parse(next.next_run)) + ", after " + jobName(next.name).toLowerCase() + "." : ""));
    }
    return h("div", null, h("ul", { class: "rows" }, a.runs.map(runRow)), h("p", { class: "more" }, h("a", { href: "#/activity" }, "All activity"), icon("arrow")));
  });
}

function homeView(d) {
  const o = d.overview;
  document.title = "vetrina";
  if (o.e) return [failed("ov", "The overview", o, "wide"), seasonsSection(d.seasons), shelvesSection(d.curator)];
  const v = o.v;
  return [
    { key: "h1", sig: "h1", build: () => h("h1", { class: "vh", tabindex: "-1" }, "Overview") },
    jellyfinBanner(v.jellyfin),
    {
      key: "tiles",
      sig: JSON.stringify(["t", v.posters, v.forecast && v.forecast[0], v.dry_run, d.seasons.v && d.seasons.v.seasons, d.curator.v && d.curator.v.shelves, v.jobs]),
      build: () => h("section", { class: "tiles wide", "aria-label": "Headlines" }, heroTile(v.posters), tonightTile(v), seasonTile(d.seasons), shelfTile(d.curator, v)),
    },
    changedSection(v),
    nextSection(v),
    forecastSection(v),
    seasonsSection(d.seasons),
    sourcesSection(v),
    shelvesSection(d.curator),
    scheduleSection(v),
    runsSection(d.activity, v),
  ];
}

function parseRoute() {
  const raw = location.hash.replace(/^#/, "");
  const cut = raw.indexOf("?");
  const path = cut < 0 ? raw : raw.slice(0, cut);
  let parts;
  try {
    parts = path.split("/").filter(Boolean).map(decodeURIComponent);
  } catch (error) {
    parts = ["?"];
  }
  return { name: parts[0] || "home", arg: parts[1] || "", q: new URLSearchParams(cut < 0 ? "" : raw.slice(cut + 1)) };
}

function wallFilters(q) {
  return {
    state: q.get("state") || "",
    kind: q.get("kind") || "",
    sort: ["changed", "due", "name", "year"].includes(q.get("sort")) ? q.get("sort") : "changed",
    q: q.get("q") || "",
  };
}

function wallHash(f) {
  const q = new URLSearchParams();
  if (f.state) q.set("state", f.state);
  if (f.kind) q.set("kind", f.kind);
  if (f.sort !== "changed") q.set("sort", f.sort);
  if (f.q) q.set("q", f.q);
  const s = q.toString();
  return "#/wall" + (s ? "?" + s : "");
}

function fold(text) {
  return String(text || "").normalize("NFD").replace(/[\u0300-\u036f]/g, "").toLowerCase();
}

function wallList() {
  const f = wall.f;
  const needle = fold(f.q).trim();
  const list = wall.titles.filter((t) => (!f.state || t.state === f.state) && (!f.kind || t.kind === f.kind) && (!needle || fold(t.name).includes(needle)));
  const byName = (a, b) => collator.compare(a.name || "", b.name || "");
  const sorts = {
    changed: (a, b) => (b.changed ? Date.parse(b.changed) : 0) - (a.changed ? Date.parse(a.changed) : 0) || byName(a, b),
    due: (a, b) => (a.due || "9999").localeCompare(b.due || "9999") || byName(a, b),
    name: byName,
    year: (a, b) => (b.year || 0) - (a.year || 0) || byName(a, b),
  };
  return list.sort(sorts[f.sort]);
}

function wallCard(t) {
  const name = label(t);
  let line;
  if (t.state === "changed" && t.changed) line = stamp(t.changed);
  else if (t.due) line = "due " + dayWord(t.due);
  else line = STATES[t.state] || t.state;
  return h("li", { class: "pc" },
    h("a", { class: "wl", href: "#/title/" + encodeURIComponent(t.id) },
      art(t.id, t.tag, name, "(min-width: 900px) 160px, 31vw"),
      h("span", { class: "nm" }, name),
      h("span", { class: "sub" }, badge(t.state)),
      h("span", { class: "sub dim" }, line)));
}

function wallMore() {
  const grid = main.querySelector(".wallgrid");
  if (!grid) return false;
  const next = wall.list.slice(grid.children.length, grid.children.length + CHUNK);
  add(grid, next.map(wallCard));
  wall.shown = grid.children.length;
  const sentinel = main.querySelector(".sentinel");
  if (sentinel) {
    sentinel.hidden = wall.shown >= wall.list.length;
    wall.io.unobserve(sentinel);
    if (!sentinel.hidden) wall.io.observe(sentinel);
  }
  tick();
  return next.length > 0;
}

function wallControls() {
  const f = wall.f;
  const search = h("input", { type: "search", id: "q", value: f.q, placeholder: "Search titles", autocomplete: "off", spellcheck: "false" });
  let timer = 0;
  search.addEventListener("input", () => {
    clearTimeout(timer);
    timer = setTimeout(() => {
      wall.f.q = search.value;
      wallUpdate(true);
    }, 140);
  });
  const select = (id, text, value, options, key) => {
    const el = h("select", { id }, options.map(([v, t]) => h("option", { value: v }, t)));
    el.value = value;
    el.addEventListener("change", () => {
      wall.f[key] = el.value;
      wallUpdate(true);
    });
    return h("label", { class: "field" }, h("span", { class: "fl", text }), el);
  };
  const chips = h("div", { class: "chips", role: "group", "aria-label": "Filter by state" });
  wall.chips = chips;
  return h("section", { class: "controls wide", "aria-label": "Filters" },
    h("h1", { class: "vh", tabindex: "-1" }, "Wall of titles"),
    h("label", { class: "searchbox" }, icon("search"), h("span", { class: "vh" }, "Search titles by name"), search),
    chips,
    h("div", { class: "selects" },
      select("sort", "Sort", f.sort, [["changed", "Recently changed"], ["due", "Due soonest"], ["name", "Name"], ["year", "Newest year"]], "sort"),
      select("kind", "Show", f.kind, [["", "Movies and series"], ["Movie", "Movies"], ["Series", "Series"]], "kind")),
    h("p", { class: "count", "aria-live": "polite" }));
}

function wallChips() {
  const counts = { "": wall.titles.length };
  for (const t of wall.titles) counts[t.state] = (counts[t.state] || 0) + 1;
  const items = [["", "All"]].concat(Object.entries(STATES)).filter(([k]) => counts[k] || k === wall.f.state);
  wall.chips.replaceChildren(...items.map(([k, text]) => h("button", {
    type: "button",
    class: "fchip" + (k ? " st-" + k : ""),
    "aria-pressed": String(wall.f.state === k),
    on: {
      click() {
        wall.f.state = k;
        wallUpdate(true);
      },
    },
  }, k ? h("i", { class: "st-i", "aria-hidden": "true" }) : null, text + " ", h("span", { class: "cnt" }, nf.format(counts[k] || 0)))));
  const count = main.querySelector(".controls .count");
  if (count) count.textContent = wall.list.length === wall.titles.length ? plural(wall.titles.length, "title", "titles") : nf.format(wall.list.length) + " of " + plural(wall.titles.length, "title", "titles");
}

function wallSections(res) {
  const sections = [];
  if (res.v && res.v.jellyfin) sections.push(jellyfinBanner(res.v.jellyfin));
  sections.push({ key: "wall-controls", sig: "c" + wall.cv, build: wallControls });
  if (res.e) {
    sections.push(failed("wall", "The titles", res, "wide"));
    return sections;
  }
  sections.push({
    key: "wall-grid",
    sig: JSON.stringify([wall.f.state, wall.f.kind, wall.f.sort, fold(wall.f.q).trim(), wall.list]),
    build() {
      if (!wall.titles.length) return h("section", { class: "wide" }, blank("No titles yet.", "vetrina has not seen the library."));
      if (!wall.list.length) return h("section", { class: "wide" }, blank("Nothing matches these filters."));
      const grid = h("ol", { class: "prints wallgrid", "aria-label": "Titles" }, wall.list.slice(0, Math.max(CHUNK, wall.shown)).map(wallCard));
      const sentinel = h("div", { class: "sentinel", "aria-hidden": "true" });
      if (wall.io) wall.io.disconnect();
      wall.io = new IntersectionObserver((entries) => {
        if (entries.some((e) => e.isIntersecting)) wallMore();
      }, { rootMargin: "1200px 0px" });
      wall.io.observe(sentinel);
      return h("section", { class: "wide" }, grid, sentinel);
    },
  });
  return sections;
}

function wallUpdate(fromControls) {
  if (fromControls) {
    wall.shown = 0;
    history.replaceState(history.state, "", wallHash(wall.f));
  }
  wall.list = wall.titles ? wallList() : [];
  paint(main, wallSections(wall.res));
  if (wall.titles) wallChips();
  const sentinel = main.querySelector(".sentinel");
  if (sentinel) sentinel.hidden = main.querySelector(".wallgrid").children.length >= wall.list.length;
}

function wallView(d, r, fresh) {
  document.title = "Wall · vetrina";
  if (fresh || !wall) wall = { f: wallFilters(r.q), cv: 0, shown: 0, titles: null, list: [], io: null, chips: null, res: null };
  wall.res = d.titles;
  wall.titles = d.titles.v ? d.titles.v.titles : null;
  wall.list = wall.titles ? wallList() : [];
  return null;
}

function poolTile(p, i, name) {
  const flags = [];
  if (p.on_display) flags.push(chip("On display", "ok", "check"));
  if (p.next_try) flags.push(chip("Next", "acc", "arrow"));
  if (p.jellyfin_pick) flags.push(chip("Jellyfin's pick", "", "star"));
  return h("li", { class: "pc" + (p.on_display ? " current" : "") },
    h("div", { class: "pp" },
      h("span", { class: "idx" }, String(i + 1)),
      zoom(p, "Pool poster " + (i + 1) + " for " + name, remote(p, "Pool poster " + (i + 1) + " for " + name)),
      flags.length ? h("p", { class: "flags" }, flags) : null),
    h("p", { class: "sub" }, describe(p)),
    size(p) ? h("p", { class: "sub dim" }, size(p)) : null);
}

function tight(p) {
  return p && p.width && p.height ? p.width + "×" + p.height : "";
}

function lookAlikes(t, pool, name) {
  const list = pool.aside || [];
  if (!list.length) return null;
  const at = new Map(pool.posters.map((p, i) => [p.key, i]));
  const groups = new Map();
  for (const a of list) {
    if (!groups.has(a.alike)) groups.set(a.alike, []);
    groups.get(a.alike).push(a);
  }
  const rank = (key) => (at.has(key) ? at.get(key) : 99);
  const order = [...groups.entries()].sort((x, y) => y[1].length - x[1].length || rank(x[0]) - rank(y[0]));
  const group = ([key, copies]) => {
    const i = at.get(key);
    const kept = i == null ? { key } : pool.posters[i];
    const keptName = (i == null ? "The poster that stays" : "Pool poster " + (i + 1)) + " for " + name;
    return h("li", { class: "lgroup" },
      h("div", { class: "lkeep" },
        h("div", { class: "pp" },
          i == null ? null : h("span", { class: "idx" }, String(i + 1)),
          zoom(kept, keptName, remote(kept, keptName)),
          h("p", { class: "flags" }, chip("stays", "ok", "check"))),
        tight(kept) ? h("p", { class: "sub" }, tight(kept)) : null),
      h("div", null,
        h("p", { class: "lhead" }, plural(copies.length, "copy", "copies") + " set aside"),
        h("ol", { class: "lcopies" }, copies.slice().sort((a, b) => a.distance - b.distance).map((c, j) => {
          const label = "Copy " + (j + 1) + " set aside, like " + keptName.charAt(0).toLowerCase() + keptName.slice(1);
          return h("li", null, zoom(c, label, remote(c, label)), tight(c) ? h("p", { class: "sub" }, tight(c)) : null, c.provider ? h("p", { class: "sub dim" }, provider(c.provider)) : null);
        }))));
  };
  const el = details("aside-" + t.id, plural(list.length, "look-alike", "look-alikes") + " set aside", h("div", null,
    note("Copies of the same artwork are set aside, and the best one stays in the pool."),
    h("ol", { class: "lgroups" }, order.map(group))), false);
  el.classList.add("lookalikes");
  return el;
}

function historyItem(e, name) {
  const pics = e.poster ? h("span", { class: "hpics" }, e.replaced && e.replaced !== "original" ? remote(e.replaced, "Before", "thumb") : null, e.replaced && e.replaced !== "original" ? icon("arrow") : null, remote(e.poster, "After", "thumb")) : null;
  return h("li", { class: "hist" }, pics,
    h("div", null,
      h("p", null, h("strong", null, ACTIONS[e.action] || e.action), " · ", stamp(e.at, "when"), e.dry_run ? h("span", { class: "tag" }, "dry run") : null, triggerTag(e.trigger)),
      e.detail ? h("p", { class: "sub" }, e.detail) : null,
      was(e.replaced) ? h("p", { class: "sub dim" }, was(e.replaced)) : null,
      h("p", { class: "sub dim" }, jobName(e.job))));
}

function compareBlock(t, name, sharpen) {
  const holder = h("figure");
  const button = h("button", { type: "button", class: "btn", "aria-expanded": "false" }, icon("flip"), h("span", null, "Compare with the saved original"));
  const set = (on) => {
    if (on && !holder.firstChild) holder.append(original(t.id, name), h("figcaption", null, "Original · " + megabytes(t.original.bytes || 0)));
    if (on && sharpen) sharpen();
    holder.hidden = !on;
    if (holder.parentNode) holder.parentNode.dataset.n = holder.parentNode.querySelectorAll("figure:not([hidden])").length;
    button.setAttribute("aria-expanded", String(on));
    button.lastChild.textContent = on ? "Hide the original" : "Compare with the saved original";
    if (on) comparing.add(t.id);
    else comparing.delete(t.id);
  };
  holder.hidden = true;
  button.addEventListener("click", () => set(holder.hidden));
  return { holder, button, set };
}

function titleView(d, r) {
  const res = d.title;
  if (res.e) {
    document.title = "Title · vetrina";
    if (res.e.status === 404) return [block("t-none", ["t404", r.arg], "wide", "Title not found", null, () => h("div", null, blank("vetrina knows no title with this address.", "It may have left the library."), h("p", { class: "more" }, h("a", { href: "#/wall" }, "Back to the wall"), icon("arrow"))))];
    return [failed("t", "The title", res, "wide")];
  }
  const t = res.v;
  const name = label(t);
  document.title = name + " · vetrina";
  const facts = [
    ["State", badge(t.state)],
    ["Kind", [t.kind || "Unknown", t.year ? " · " + t.year : ""]],
    ["Last change", t.changed ? [F.full.format(new Date(Date.parse(t.changed))), " · ", stamp(t.changed)] : "never"],
    ["Next change", t.due ? dayWord(t.due) : ["held", "kept", "no_poster"].includes(t.state) ? "not rotated" : "not in the next two weeks"],
    ["On display", t.provider === "original" ? "the original poster" : describe(t)],
    ["Saved original", t.original && t.original.saved ? megabytes(t.original.bytes || 0) : "none"],
  ];
  const head = {
    key: "t-hero",
    sig: JSON.stringify(["h", t.id, t.tag, t.name, t.state, t.changed, t.due, t.provider, t.language, t.original, t.kind, t.year]),
    build() {
      const coming = t.pool && t.pool.posters.find((p) => p.next_try);
      const nextArt = coming ? remote(coming, "Next poster for " + name, "big") : null;
      const sharpen = () => {
        if (nextArt && nextArt.parentNode) nextArt.replaceWith(remote(coming, "Next poster for " + name, "big", true));
      };
      const cmp = t.original && t.original.saved ? compareBlock(t, name, coming && coming.key ? sharpen : null) : null;
      const now = h("figure", null, art(t.id, t.tag, name, "(min-width: 900px) 280px, 60vw", "big"), h("figcaption", null, "Now"));
      const next = coming ? h("figure", null, nextArt, h("figcaption", null, "Next" + (t.due ? ", " + dayWord(t.due) : "") + " · " + describe(coming))) : null;
      const el = h("section", { class: "hero wide window" },
        backLink("#/wall"),
        h("div", { class: "frames", "data-n": next ? 2 : 1 }, now, next, cmp ? cmp.holder : null),
        h("div", { class: "facts" },
          h("h1", { tabindex: "-1" }, name),
          h("dl", null, facts.map(([k, v]) => h("div", null, h("dt", null, k), h("dd", null, v)))),
          cmp ? cmp.button : null));
      if (cmp && comparing.has(t.id)) cmp.set(true);
      return el;
    },
  };
  const pool = t.pool;
  const said = poolNotes.get(t.id);
  const busy = poolBusy.has(t.id);
  const poolSec = block("t-pool", ["p", pool, t.state, canAct(), busy, said], "wide", "The pool", pool ? () => [plural(pool.posters.length, "poster", "posters") + " · fetched ", stamp(pool.fetched)] : null, () => {
    const kids = [];
    if (said) kids.push(h("p", { class: "pnote" + (said.ok ? "" : " bad") }, icon(said.ok ? "check" : "warn"), h("span", null, said.text)));
    if (!pool) {
      kids.push(blank("No pool yet.", "vetrina looks up posters the next time this title is due."));
      return h("div", null, kids);
    }
    if (!pool.usable) kids.push(note("This pool is due for a refresh: the next run looks the posters up again before it picks one.", "warnnote"));
    if (["held", "kept", "no_poster"].includes(t.state)) kids.push(note("vetrina does not rotate this title (" + (STATES[t.state] || t.state).toLowerCase() + ")."));
    kids.push(h("ol", { class: "prints pool" }, pool.posters.map((p, i) => poolTile(p, i, name))));
    kids.push(lookAlikes(t, pool, name));
    return h("div", null, kids);
  }, canAct() ? () => {
    const ic = icon("refresh");
    if (busy) ic.classList.add("spin");
    return h("button", { type: "button", class: "btn", "data-act": "pool", "aria-disabled": busy ? "true" : null, on: { click: (event) => {
      if (!poolBusy.has(t.id)) askOne(event.currentTarget, t, name);
    } } }, ic, busy ? "Refreshing…" : "Refresh pool");
  } : null);
  const histSec = block("t-hist", ["h", t.history], "", "History", null, () => t.history.length
    ? h("ol", { class: "rows hlist" }, t.history.map((e) => historyItem(e, name)))
    : blank("No change recorded for this title.", "The journal starts with this release."));
  const tagsSec = block("t-tags", ["g", t.seasons, t.shelves], "", "Seasons and shelves", null, () => {
    const kids = [];
    if (t.seasons.length) {
      kids.push(h("table", { class: "hbars conf" },
        h("caption", { class: "vh" }, "How sure the curator is that this title fits each season"),
        h("thead", null, h("tr", null, h("th", { scope: "col" }, "Season"), h("th", { scope: "col" }, "Confidence"), h("th", { scope: "col", class: "vh" }, "Percent"))),
        h("tbody", null, t.seasons.map((s) => h("tr", null,
          h("th", { scope: "row" },
            h("a", { href: "#/season/" + encodeURIComponent(s.key) }, s.name),
            h("span", { class: "sub" }, (s.active ? "on now, " : "") + (s.member == null ? "no collection" : s.member ? "in the collection" : "not in the collection"))),
          h("td", { class: "hb" }, h("span", { class: "hbar", vars: { "--v": s.confidence || 0 } })),
          h("td", { class: "val" }, s.confidence == null ? "—" : pf.format(s.confidence)))))));
    } else kids.push(note("No season claims this title."));
    if (t.shelves.length) kids.push(h("p", { class: "shelfchips" }, "Shelves: ", t.shelves.map((s) => h("a", { class: "chip", href: "#/shelf/" + encodeURIComponent(s.id) }, s.name))));
    else kids.push(note("Not on any shelf this week."));
    return h("div", null, kids);
  });
  return [jellyfinBanner(t.jellyfin), head, poolSec, histSec, tagsSec];
}

function memberCard(m) {
  const name = label(m);
  return h("li", { class: "pc" }, h("a", { class: "wl", href: "#/title/" + encodeURIComponent(m.id) },
    art(m.id, m.tag, name, "(min-width: 900px) 160px, 31vw"),
    h("span", { class: "nm" }, name),
    m.year ? h("span", { class: "sub dim" }, String(m.year)) : null));
}

function members(list, unknown) {
  if (list == null) return blank(unknown || "Members unknown.", "Jellyfin did not answer.");
  if (!list.length) return blank("The collection is empty.");
  return h("ol", { class: "prints wallgrid" }, list.map(memberCard));
}

function cover(c, name) {
  const pile = () => collage(c.members, name, "big");
  return c.tag ? art(c.id, c.tag, name, "(min-width: 900px) 280px, 60vw", "big", pile) : pile();
}

function blurb(text) {
  return text ? h("p", { class: "blurb" }, text) : null;
}

function backLink(fallback) {
  const a = h("a", { href: fallback }, icon("back"), "Back");
  a.addEventListener("click", (event) => {
    if (navigations > 0) {
      event.preventDefault();
      history.back();
    }
  });
  return h("p", { class: "crumb" }, a);
}

function seasonView(d, r) {
  const res = d.seasons;
  if (res.e) return [failed("se", "Seasons", res, "wide")];
  const all = res.v;
  const s = all.seasons.find((x) => x.key === r.arg);
  document.title = (s ? s.name : "Season") + " · vetrina";
  if (!s) return [block("se-none", ["x", r.arg], "wide", "Season not found", null, () => blank("No season is configured with this key."))];
  const o = s.occurrence;
  const c = s.collection;
  return [
    jellyfinBanner(all.jellyfin),
    {
      key: "se-hero",
      sig: JSON.stringify(["se", s, all.today, all.enabled]),
      build: () => h("section", { class: "hero wide window" }, backLink("#/"),
        h("div", { class: "frames", "data-n": 1 }, c ? cover(c, s.name + " collection") : h("div", { class: "print tile big" }, h("span", { class: "tp" }, s.name), h("span", { class: "tl" }, "no collection"))),
        h("div", { class: "facts" },
          h("h1", { tabindex: "-1" }, s.name),
          h("p", { class: "lead" + (s.active ? " live" : "") }, s.active ? icon("check") : icon("clock"), all.enabled ? seasonState(s) : "seasons are turned off"),
          s.active && o ? meter(o.day / o.days, "day " + o.day + " of " + o.days) : null,
          c ? blurb(c.overview) : null,
          h("dl", null,
            o ? h("div", null, h("dt", null, "Window"), h("dd", null, F.dm.format(day(o.from)) + " – " + F.dm.format(day(o.until)) + " · " + plural(o.days, "day", "days"))) : null,
            h("div", null, h("dt", null, "Rule"), h("dd", null, h("code", null, s.window || "none"))),
            h("div", null, h("dt", null, "Classified"), h("dd", null, s.classified == null ? "not yet" : plural(s.classified, "title", "titles") + " at " + pf.format(all.min_confidence) + " confidence or more")),
            h("div", null, h("dt", null, "Collection"), h("dd", null, c ? c.name + (c.members ? " · " + plural(c.members.length, "title", "titles") : "") : "created when the window opens, with at least " + all.min_items + " titles"))),
          ribbon([s], all.today, false))),
    },
    block("se-members", ["sm", c], "wide", "In the collection", null, () => (c ? members(c.members) : blank("There is no collection right now.", s.active ? "It appears after the next seasons run." : "It is created when the window opens and removed when it closes."))),
  ];
}

function shelfView(d, r) {
  const res = d.curator;
  if (res.e) return [failed("sf", "The shelves", res, "wide")];
  const c = res.v;
  const s = c.shelves.find((x) => x.id === r.arg);
  document.title = (s ? s.name : "Shelf") + " · vetrina";
  if (!s) return [block("sf-none", ["x", r.arg], "wide", "Shelf not found", null, () => blank("This shelf is no longer on display.", "The curator replaces its shelves every week."))];
  const others = c.shelves.filter((x) => x.id !== s.id);
  return [
    jellyfinBanner(c.jellyfin),
    {
      key: "sf-hero",
      sig: JSON.stringify(["sf", s.id, s.name, s.created_at, s.tag, s.overview, c.model, s.members && s.members.slice(0, 4), s.members && s.members.length, others.map((x) => [x.id, x.name])]),
      build: () => h("section", { class: "hero wide window" }, backLink("#/"),
        h("div", { class: "frames", "data-n": 1 }, cover(s, s.name)),
        h("div", { class: "facts" },
          h("h1", { tabindex: "-1" }, s.name),
          h("p", { class: "lead" }, "Built by ", h("code", null, c.model), " · ", stamp(s.created_at, "when"), s.members ? " · " + plural(s.members.length, "title", "titles") : ""),
          blurb(s.overview),
          others.length ? h("p", { class: "shelfchips" }, "Other shelves: ", others.map((x) => h("a", { class: "chip", href: "#/shelf/" + encodeURIComponent(x.id) }, x.name))) : null)),
    },
    block("sf-members", ["sfm", s.members], "wide", "On the shelf", null, () => members(s.members)),
  ];
}

function changeList(run) {
  const swaps = run.changes.filter((c) => c.poster && c.action !== "pool");
  const pooled = run.changes.filter((c) => c.action === "pool");
  const rest = run.changes.filter((c) => !c.poster && c.action !== "pool");
  const kids = [];
  if (pooled.length) {
    const line = (c) => h("li", null, c.item ? h("a", { href: "#/title/" + encodeURIComponent(c.item) }, c.subject) : h("span", null, c.subject), c.detail ? h("span", { class: "dim" }, " · " + c.detail) : null);
    kids.push(h("ul", { class: "rows changes pooled" }, pooled.slice(0, 6).map(line)));
    if (pooled.length > 6) kids.push(details("run-" + run.started + run.job + "-pools", "Show " + plural(pooled.length - 6, "more title", "more titles"), h("ul", { class: "rows changes pooled" }, pooled.slice(6).map(line))));
  }
  if (swaps.length) {
    const cards = swaps.map((c) => {
      const name = c.subject;
      const inner = [remote(c.poster, name), c.replaced && c.replaced !== "original" && c.replaced.key ? remote(c.replaced, "Before: " + name, "pin") : null];
      return h("li", { class: "pc" },
        c.item ? h("a", { class: "stack", href: "#/title/" + encodeURIComponent(c.item), "aria-label": name }, inner) : h("div", { class: "stack" }, inner),
        h("p", { class: "nm" }, name),
        h("p", { class: "sub" }, describe(c.poster)),
        was(c.replaced) ? h("p", { class: "sub dim" }, was(c.replaced)) : null);
    });
    const shown = cards.slice(0, 12);
    kids.push(h("ol", { class: "prints swaps" }, shown));
    if (cards.length > 12) kids.push(details("run-" + run.started + run.job + "-more", "Show " + plural(cards.length - 12, "more poster", "more posters"), h("ol", { class: "prints swaps" }, cards.slice(12))));
  }
  if (rest.length) {
    kids.push(h("ul", { class: "rows changes" }, rest.map((c) => h("li", null,
      h("span", { class: "act" }, ACTIONS[c.action] || c.action),
      c.item && ["keep", "restore", "classify"].includes(c.action) ? h("a", { href: "#/title/" + encodeURIComponent(c.item) }, c.subject) : h("span", null, c.subject),
      c.detail ? h("span", { class: "dim" }, " · " + c.detail) : null))));
  }
  if (run.cut) kids.push(note(plural(run.cut, "more change was", "more changes were") + " not kept in the journal."));
  return kids;
}

function errorBox(key, errs, count, cut) {
  const item = (e) => h("li", null, h("code", null, e));
  const el = details(key + "-err", [icon("warn"), plural(count, "error", "errors")], h("div", { class: "errs" },
    h("ol", null, errs.slice(0, 3).map(item)),
    errs.length > 3 ? details(key + "-err-all", "Show " + plural(errs.length - 3, "more error", "more errors"), h("ol", { start: "4" }, errs.slice(3).map(item))) : null,
    cut ? note(plural(cut, "more error was", "more errors were") + " not kept.") : null), true);
  el.classList.add("errbox");
  return el;
}

function runCard(run) {
  const errs = run.errors || [];
  const errorCount = errs.length + (run.errors_cut || 0);
  const key = "run-" + run.job + "-" + run.started;
  return {
    key,
    sig: JSON.stringify(run),
    build: () => h("article", { class: "card wide runcard" + (errorCount ? " bad" : "") },
      h("header", { class: "rh" },
        h("h2", null, jobName(run.job)),
        h("p", { class: "meta" }, stamp(run.started, "both"), " · " + (run.duration_secs < 10 ? run.duration_secs.toFixed(1) : Math.round(run.duration_secs)) + " s"),
        h("p", { class: "tags" },
          h("span", { class: "tag" }, TRIGGERS[run.trigger] ? TRIGGERS[run.trigger][1] : "scheduled"),
          run.dry_run ? h("span", { class: "tag warn" }, icon("eye"), "dry run") : null,
          outcome(run),
          run.skipped ? h("span", { class: "dim" }, nf.format(run.skipped) + " skipped") : null,
          run.aside ? h("span", { class: "dim" }, plural(run.aside, "look-alike", "look-alikes") + " set aside") : null)),
      errorCount ? errorBox(key, errs, errorCount, run.errors_cut) : null,
      run.changes.length ? changeList(run) : run.changed ? note(plural(run.changed, "change", "changes") + ", none kept in the journal.") : errorCount ? null : note("Nothing to change.")),
  };
}

function activityQuery(q) {
  const out = new URLSearchParams({ limit: runLimit });
  if (q.get("job")) out.set("job", q.get("job"));
  if (q.get("errors") === "1") out.set("errors", "1");
  return out.toString();
}

function older() {
  runLimit = Math.min(500, runLimit + 20);
  render(false);
}

function activityView(d, r) {
  document.title = "Activity · vetrina";
  const res = d.activity;
  const job = r.q.get("job") || "";
  const errorsOnly = r.q.get("errors") === "1";
  if (res.e) return [failed("act", "The activity", res, "wide")];
  const a = res.v;
  for (const x of a.runs) seenJobs.add(x.job);
  if (job) seenJobs.add(job);
  const known = d.overview.v ? d.overview.v.jobs.map((x) => x.name) : [];
  const jobs = known.concat([...seenJobs].filter((x) => !known.includes(x)).sort());
  const runs = a.runs.filter((x) => (!job || x.job === job) && (!errorsOnly || (x.errors || []).length || x.errors_cut));
  const link = (j, e) => {
    const q = new URLSearchParams();
    if (j) q.set("job", j);
    if (e) q.set("errors", "1");
    const s = q.toString();
    return "#/activity" + (s ? "?" + s : "");
  };
  const head = {
    key: "act-head",
    sig: JSON.stringify(["ah", a.total, jobs, job, errorsOnly, a.runs.length]),
    build: () => h("section", { class: "controls wide", "aria-label": "Activity filters" },
      h("h1", { tabindex: "-1" }, "Activity"),
      h("p", { class: "count" }, a.total ? plural(a.total, "run", "runs") + (job || errorsOnly ? " match" : " recorded") + ", newest first" : ""),
      a.total || job || errorsOnly ? h("nav", { class: "chips", "aria-label": "Filter runs" },
        h("a", { class: "fchip", href: link("", errorsOnly), "aria-current": job ? null : "true" }, "All jobs"),
        jobs.map((j) => h("a", { class: "fchip", href: link(j, errorsOnly), "aria-current": j === job ? "true" : null }, jobName(j))),
        h("a", { class: "fchip", href: link(job, !errorsOnly), "aria-current": errorsOnly ? "true" : null }, icon("warn"), "With errors")) : null),
  };
  const out = [head];
  if (!a.runs.length && !job && !errorsOnly) {
    out.push(block("act-empty", ["ae"], "wide", "No runs yet", null, () => blank("Nothing has been recorded.", "The journal starts with this release: every scheduled or manual run lands here, with its changes and errors.")));
    return out;
  }
  if (!runs.length) out.push(block("act-none", ["an", job, errorsOnly], "wide", "No matching runs", null, () => blank("No recorded run matches these filters.")));
  out.push(...runs.map(runCard));
  if (a.runs.length < a.total) {
    out.push({
      key: "act-more",
      sig: JSON.stringify(["am", a.runs.length, a.total]),
      build: () => h("p", { class: "wide more center" }, h("button", { type: "button", class: "btn", on: { click: older } }, "Load older runs (" + nf.format(a.total - a.runs.length) + " more)")),
    });
  }
  return out;
}

function say(text) {
  const el = document.getElementById("say");
  el.textContent = "";
  setTimeout(() => {
    el.textContent = text;
  }, 60);
}

function repaint() {
  if (lastPaint) paint(main, lastPaint.view.render(lastPaint.d, lastPaint.r));
}

function about(secs) {
  if (secs < 1) return "under a second";
  if (secs < 10) return "a few seconds";
  if (secs < 60) return "under a minute";
  if (secs < 5400) return "about " + plural(Math.round(secs / 60), "minute", "minutes");
  return "about " + plural(Math.round(secs / 3600), "hour", "hours");
}

function lasted(secs) {
  return secs < 90 ? Math.max(1, Math.round(secs)) + " s" : Math.round(secs / 60) + " min";
}

function pace() {
  const s = pools.s;
  const secs = s && s.started && s.finished && s.total ? (Date.parse(s.finished) - Date.parse(s.started)) / 1000 : 0;
  return secs > 0 ? secs / s.total : 0.3;
}

function verdict(r) {
  if (!r.errors) return { kind: "ok", title: "Pools refreshed", pill: "Pools refreshed" };
  if (!r.pools) return { kind: "bad", title: "The refresh failed", pill: "Pool refresh failed" };
  return { kind: "warn", title: "Pools refreshed, with errors", pill: "Pools refreshed, " + plural(r.errors, "error", "errors") };
}

function sheetEl() {
  if (sheet.el) return sheet.el;
  const el = h("dialog", { class: "sheet", "aria-labelledby": "sheet-t", "aria-describedby": "sheet-d" });
  el.addEventListener("click", (event) => {
    if (event.target === el) el.close();
  });
  el.addEventListener("close", () => {
    if (sheet.mode === "result") {
      pools.done = false;
      renderPill();
    }
    sheet.mode = "";
    sheet.parts = null;
    let back = sheet.opener && sheet.opener.isConnected && !sheet.opener.closest("[hidden]") ? sheet.opener : null;
    if (!back && sheet.act) back = main.querySelector("[data-act='" + sheet.act + "']");
    (back || main).focus();
  });
  document.body.append(el);
  sheet.el = el;
  return el;
}

function showSheet(mode, kids) {
  const el = sheetEl();
  sheet.mode = mode;
  sheet.parts = null;
  el.replaceChildren(h("div", { class: "sheet-in" }, h("div", { class: "grab", "aria-hidden": "true" }), kids));
  if (!el.open) el.showModal();
  const first = el.querySelector("[data-first]");
  if (first) first.focus();
}

function closeSheet() {
  if (sheet.el && sheet.el.open) sheet.el.close();
}

function sheetHead(title, text, kind) {
  return [
    h("div", { class: "sicon" + (kind ? " " + kind : ""), "aria-hidden": "true" }, icon(kind === "ok" ? "check" : kind ? "warn" : "refresh")),
    h("h2", { id: "sheet-t" }, title),
    h("p", { id: "sheet-d" }, text),
  ];
}

function sheetAsk(goText, go) {
  const problem = h("p", { class: "serr", role: "alert" });
  const button = h("button", { type: "button", class: "go" }, goText);
  button.addEventListener("click", async () => {
    if (button.getAttribute("aria-disabled")) return;
    button.setAttribute("aria-disabled", "true");
    problem.replaceChildren();
    const failed = await go();
    if (failed && sheet.el.contains(button)) {
      button.removeAttribute("aria-disabled");
      problem.replaceChildren(icon("warn"), h("span", null, failed));
    }
  });
  return [problem, h("div", { class: "acts" }, h("button", { type: "button", class: "ghost", "data-first": "", on: { click: closeSheet } }, "Cancel"), button)];
}

function pills(list) {
  return h("ul", { class: "pills" }, list.filter(Boolean).map((x) => h("li", null, x)));
}

function keep(text) {
  return h("p", { class: "keep" }, icon("check"), h("span", null, text));
}

function poolResult(r) {
  const n = Number(r.posters) || 0;
  const aside = r.aside ? " " + plural(r.aside, "look-alike", "look-alikes") + " set aside." : "";
  if (r.was == null) return "Pool refreshed: " + plural(n, "poster", "posters") + "." + aside;
  if (!r.was) return "Pool built: " + plural(n, "poster", "posters") + "." + aside;
  if (r.was === n) return "Pool refreshed: still " + plural(n, "poster", "posters") + "." + aside;
  return "Pool refreshed: " + plural(n, "poster", "posters") + ", was " + nf.format(r.was) + "." + aside;
}

function askOne(opener, t, name) {
  const pool = t.pool;
  const per = pace();
  sheet.opener = opener;
  sheet.act = "pool";
  showSheet("one", [
    sheetHead("Refresh the pool for " + name + "?", pool
      ? "vetrina asks Jellyfin again for every poster on offer and rebuilds this title's " + plural(pool.posters.length, "alternative", "alternatives") + "."
      : "vetrina asks Jellyfin for every poster on offer and builds this title's pool."),
    pills([about(per), pool ? "pool built " + rel(Date.parse(pool.fetched)) : "no pool yet"]),
    keep("The poster on display stays as it is."),
    sheetAsk("Refresh pool", () => {
      closeSheet();
      refreshOne(t);
      return null;
    }),
  ]);
}

async function refreshOne(t) {
  poolBusy.add(t.id);
  poolNotes.delete(t.id);
  repaint();
  let said;
  try {
    said = { ok: true, text: poolResult(await post("api/titles/" + encodeURIComponent(t.id) + "/pool")) };
  } catch (e) {
    said = { ok: false, text: refusal(e) };
    if (e.status === 405 && overview && overview.v) overview.v.actions = false;
  }
  poolBusy.delete(t.id);
  poolNotes.set(t.id, said);
  say(said.text);
  repaint();
  render(false);
}

function askAll(opener, v) {
  const n = v.posters.titles;
  const per = pace();
  const next = v.posters.enabled && v.jobs.find((j) => j.name === "posters" && j.enabled && j.next_run);
  sheet.opener = opener;
  sheet.act = "pools";
  showSheet("all", [
    sheetHead("Refresh every pool?", (n ? "All " + plural(n, "title is", "titles are") : "Every title is") + " looked up again, one after the other." + (next ? " The posters run " + when(Date.parse(next.next_run)) + " then picks from the fresh pools." : "")),
    pills([n ? plural(n, "title", "titles") : null, n ? about(per * n) : null, "runs in the background"]),
    keep("No poster changes now. Nothing is written to Jellyfin."),
    sheetAsk(n ? "Refresh " + plural(n, "pool", "pools") : "Refresh every pool", startAll),
  ]);
}

async function startAll() {
  try {
    await post("api/pools");
  } catch (e) {
    if (e.status === 409 && e.busy === "posters.pools") {
      await pollPools();
      progressSheet();
      return null;
    }
    if (e.status === 405 && overview && overview.v) {
      overview.v.actions = false;
      repaint();
    }
    return refusal(e);
  }
  pools.done = false;
  pools.since = now();
  pools.s = Object.assign({}, pools.s, { running: true, done: 0, current: null, result: null, finished: null });
  progressSheet();
  repaint();
  pollPools();
  return null;
}

function openProgress(opener) {
  sheet.opener = opener;
  sheet.act = "pools";
  if (pools.s && pools.s.running) progressSheet();
  else resultSheet();
}

function progressSheet() {
  const s = pools.s;
  if (!s || !s.running) {
    resultSheet();
    return;
  }
  const fill = h("span");
  const meter = h("div", { class: "pbar", role: "progressbar", "aria-labelledby": "sheet-t", "aria-valuemin": "0" }, fill);
  const current = h("strong");
  const count = h("strong");
  const total = h("span");
  showSheet("progress", [
    h("h2", { id: "sheet-t" }, "Refreshing pools"),
    h("p", { id: "sheet-d" }, "Hiding this sheet does not stop the work: the count stays in the status bar."),
    meter,
    h("p", { class: "now" }, h("span", null, "now: ", current), h("span", null, count, total)),
    h("div", { class: "acts" }, h("button", { type: "button", class: "ghost", "data-first": "", on: { click: closeSheet } }, "Hide")),
  ]);
  sheet.parts = { meter, fill, current, count, total };
  updateProgress();
}

function updateProgress() {
  const p = sheet.parts;
  const s = pools.s;
  if (sheet.mode !== "progress" || !p || !s) return;
  const share = s.total ? Math.min(1, s.done / s.total) : 0;
  p.fill.style.setProperty("--v", share);
  p.meter.setAttribute("aria-valuemax", String(s.total || 0));
  p.meter.setAttribute("aria-valuenow", String(s.done || 0));
  p.current.textContent = s.current || "starting";
  p.count.textContent = nf.format(s.done || 0);
  p.total.textContent = " of " + nf.format(s.total || 0);
}

function resultSheet() {
  const s = pools.s;
  const r = s && s.result;
  if (!r) {
    closeSheet();
    return;
  }
  const where = h("a", { href: "#/activity?job=posters.pools" }, "Activity");
  where.addEventListener("click", closeSheet);
  const took = s.started && s.finished ? (Date.parse(s.finished) - Date.parse(s.started)) / 1000 : 0;
  const box = (n, text, bad) => h("div", { class: bad ? "bad" : "" }, h("dt", null, bad ? icon("warn") : null, text), h("dd", null, nf.format(n || 0)));
  const v = verdict(r);
  const when = ["Finished ", stamp(s.finished, "when"), took > 0 ? " after " + lasted(took) : ""];
  showSheet("result", [
    sheetHead(v.title, v.kind === "bad"
      ? when.concat([" with ", plural(r.errors, "error", "errors"), " and no pool rebuilt. Jellyfin may have been unreachable: the errors are listed under ", where, "."])
      : when.concat([". The run is listed under ", where, "."]), v.kind),
    v.kind === "bad" ? null : h("dl", { class: "stat" },
      box(r.pools, r.pools === 1 ? "pool rebuilt" : "pools rebuilt"),
      box(r.posters, "posters to choose from"),
      r.aside != null ? box(r.aside, r.aside === 1 ? "look-alike set aside" : "look-alikes set aside") : null,
      r.aside == null || r.errors ? box(r.errors, r.errors === 1 ? "error" : "errors", r.errors > 0) : null),
    h("div", { class: "acts" }, h("button", { type: "button", class: "go", "data-first": "", on: { click: closeSheet } }, "Done")),
  ]);
}

async function pollPools() {
  clearTimeout(pools.timer);
  pools.timer = 0;
  pools.asked = true;
  let s;
  try {
    s = await get("api/pools");
  } catch (e) {
    if (pools.s && pools.s.running) pools.timer = setTimeout(pollPools, 5000);
    else if (!pools.s) pools.asked = false;
    return;
  }
  const first = !pools.s;
  const was = Boolean(pools.s && pools.s.running);
  if (was && !s.running && pools.since && now() - pools.since < 15000 && !(Date.parse(s.started) >= pools.since - 10000)) {
    pools.timer = setTimeout(pollPools, 1500);
    return;
  }
  pools.s = s;
  if (s.running) pools.timer = setTimeout(pollPools, document.visibilityState === "visible" ? 1500 : 6000);
  if (was && !s.running) {
    pools.done = Boolean(s.result);
    say(s.result ? verdict(s.result).title + ": " + plural(s.result.pools, "pool", "pools") + " rebuilt, " + (s.result.aside ? plural(s.result.aside, "look-alike", "look-alikes") + " set aside, " : "") + plural(s.result.errors, "error", "errors") + "." : "The pool refresh stopped.");
    if (sheet.mode === "progress") resultSheet();
    render(false);
  } else if (first || was !== s.running) {
    repaint();
  }
  updateProgress();
  renderPill();
}

function renderPill() {
  const s = pools.s;
  if (s && s.running) {
    const ic = icon("refresh");
    ic.classList.add("spin");
    pill.className = "chip pill";
    pill.replaceChildren(ic, h("span", null, "Pools " + nf.format(s.done || 0) + " of " + nf.format(s.total || 0)), h("span", { class: "pbar mini", "aria-hidden": "true" }, h("span", { vars: { "--v": s.total ? Math.min(1, s.done / s.total) : 0 } })));
    pill.setAttribute("aria-label", "Refreshing pools, " + (s.done || 0) + " of " + (s.total || 0) + ". Show the progress");
    pill.hidden = false;
  } else if (pools.done && s && s.result) {
    const v = verdict(s.result);
    pill.className = "chip pill " + v.kind;
    pill.replaceChildren(icon(v.kind === "ok" ? "check" : "warn"), h("span", null, v.pill));
    pill.setAttribute("aria-label", v.pill + ". Show the result");
    pill.hidden = false;
  } else {
    pill.hidden = true;
  }
}

const VIEWS = {
  home: { nav: "home", paths: () => ({ seasons: "api/seasons", curator: "api/curator", activity: "api/activity?limit=5" }), render: homeView },
  wall: { nav: "wall", paths: () => ({ titles: "api/titles" }), render: wallView },
  title: { nav: "wall", paths: (r) => ({ title: "api/titles/" + encodeURIComponent(r.arg) }), render: titleView },
  season: { nav: "home", paths: () => ({ seasons: "api/seasons" }), render: seasonView },
  shelf: { nav: "home", paths: () => ({ curator: "api/curator" }), render: shelfView },
  activity: { nav: "activity", paths: (r) => ({ activity: "api/activity?" + activityQuery(r.q) }), render: activityView },
};

function skeleton() {
  main.replaceChildren(...[0, 1, 2, 3].map((i) => h("div", { class: "card sk" + (i < 2 ? " wide" : ""), "aria-hidden": "true" }, h("span"), h("span"), h("span"))));
  main.setAttribute("aria-busy", "true");
}

function missing() {
  document.title = "Not found · vetrina";
  return [block("404", ["404", location.hash], "wide", "Nothing here", null, () => h("div", null, blank("This address shows nothing."), h("p", { class: "more" }, h("a", { href: "#/" }, "Back to the overview"), icon("arrow"))))];
}

async function render(fresh) {
  const r = parseRoute();
  const view = VIEWS[r.name];
  const mine = ++generation;
  for (const a of document.querySelectorAll("nav.views a")) {
    if (a.dataset.nav === (view ? view.nav : "")) a.setAttribute("aria-current", "page");
    else a.removeAttribute("aria-current");
  }
  if (fresh) skeleton();
  const paths = Object.assign({ overview: "api/overview" }, view ? view.paths(r) : {});
  const d = await fetchAll(paths);
  if (mine !== generation) return;
  lastLoad = Date.now();
  overview = d.overview;
  if (d.overview.v) {
    const t = Date.parse(d.overview.v.now);
    if (!Number.isNaN(t) && !d.overview.stale) skew = t - Date.now();
  }
  const stale = Object.values(d).find((x) => x.stale);
  if (!stale) goodAt = lastLoad;
  staleSince = stale ? goodAt : null;
  renderStatus();
  if (canAct() && !pools.asked) pollPools();
  main.removeAttribute("aria-busy");
  lastPaint = null;
  if (!view) {
    paint(main, missing());
  } else if (r.name === "wall") {
    wallView(d, r, fresh);
    wallUpdate(false);
  } else {
    paint(main, view.render(d, r));
    lastPaint = { view, d, r };
  }
  if (fresh) {
    const y = history.state && history.state.y;
    if (y && r.name === "wall") while (document.documentElement.scrollHeight < y + innerHeight && wallMore());
    scrollTo(0, y || 0);
    if (navigations > 0) {
      const target = main.querySelector("h1") || main;
      target.focus({ preventScroll: true });
    }
  }
}

function routeChanged() {
  const r = parseRoute();
  const key = r.name + "/" + r.arg;
  if (key === lastRoute && r.name === "wall" && wall) {
    wall.f = wallFilters(r.q);
    wall.cv += 1;
    wall.shown = 0;
    wallUpdate(false);
    return;
  }
  const fresh = key !== lastRoute;
  if (fresh) poolNotes.clear();
  if (r.name === "activity" && (fresh || r.q.toString() !== activityFilter)) runLimit = 20;
  activityFilter = r.q.toString();
  lastRoute = key;
  render(fresh);
}

const THEMES = ["auto", "light", "dark"];
const THEME_TEXT = { auto: "Theme follows the system", light: "Light theme", dark: "Dark theme" };
let theme = "auto";

function applyTheme() {
  if (theme === "auto") delete document.documentElement.dataset.theme;
  else document.documentElement.dataset.theme = theme;
  const next = THEMES[(THEMES.indexOf(theme) + 1) % THEMES.length];
  themeButton.replaceChildren(icon(theme === "auto" ? "auto" : theme === "light" ? "sun" : "moon"));
  themeButton.setAttribute("aria-label", THEME_TEXT[theme] + ". Switch to: " + THEME_TEXT[next].toLowerCase());
  themeButton.title = THEME_TEXT[theme];
}

function stored(value) {
  try {
    if (value) localStorage.setItem("vetrina.theme", value);
    return localStorage.getItem("vetrina.theme");
  } catch (error) {
    return null;
  }
}

function startTheme() {
  const forced = new URLSearchParams(location.search).get("theme");
  const saved = stored();
  theme = THEMES.includes(forced) ? forced : THEMES.includes(saved) ? saved : "auto";
  applyTheme();
  themeButton.addEventListener("click", () => {
    theme = THEMES[(THEMES.indexOf(theme) + 1) % THEMES.length];
    stored(theme);
    applyTheme();
  });
}

document.addEventListener("click", (event) => {
  const a = event.target.closest && event.target.closest("a[href^='#']");
  if (!a || event.defaultPrevented || event.metaKey || event.ctrlKey || event.shiftKey) return;
  history.replaceState(Object.assign({}, history.state, { y: scrollY }), "");
});

document.getElementById("skip").addEventListener("click", (event) => {
  event.preventDefault();
  main.focus();
});

window.addEventListener("hashchange", () => {
  navigations += 1;
  routeChanged();
});

document.addEventListener("visibilitychange", () => {
  if (document.visibilityState !== "visible") return;
  if (Date.now() - lastLoad > REFRESH) render(false);
  if (pools.s && pools.s.running) pollPools();
});

pill.addEventListener("click", () => openProgress(pill));

setInterval(() => {
  if (document.visibilityState === "visible") render(false);
}, REFRESH);

setInterval(tick, 20000);

if ("scrollRestoration" in history) history.scrollRestoration = "manual";
startTheme();
renderStatus();
routeChanged();
