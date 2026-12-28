const state = { data: null, open: null, metric: null, shown: 10, pictures: false };
const num = (n, digits = 1) => new Intl.NumberFormat(host.locale, { maximumFractionDigits: digits }).format(n);
const day = (text, options = { day: "numeric", month: "short", year: "numeric" }) => {
  const only = /^\d{4}-\d\d-\d\d$/.test(text || ""), date = new Date(only ? text + "T12:00:00Z" : text || NaN);
  return isNaN(date) ? text || "" : new Intl.DateTimeFormat(host.locale, { timeZone: only ? "UTC" : host.timeZone, ...options }).format(date);
};
const span = (seconds) => (seconds >= 3600 ? `${Math.floor(seconds / 3600)} h${seconds % 3600 >= 60 ? ` ${Math.floor((seconds % 3600) / 60)} min` : ""}` : seconds >= 60 ? `${Math.floor(seconds / 60)} min${seconds % 60 ? " " + (seconds % 60) + " s" : ""}` : `${seconds} s`);
const count = (n, one, many = one + "s") => `${n} ${n === 1 ? one : many}`;
const working = (s) => (s.type || s.set_type) !== "warmup";
function setText(s) {
  const parts = [s.weight_kg != null && `${num(s.weight_kg)} kg`, s.reps != null && `${s.reps} reps`, s.distance_meters != null && (s.distance_meters >= 1000 ? `${num(s.distance_meters / 1000, 2)} km` : `${num(s.distance_meters)} m`), s.duration_seconds != null && span(s.duration_seconds)].filter(Boolean);
  return parts.join(s.distance_meters != null ? " in " : " × ") || "done";
}
/** Sets that follow each other and are alike, as "3 × (50 kg × 8 reps)". */
function sets(list) {
  const groups = [];
  for (const s of list || []) {
    const text = setText(s) + (working(s) ? "" : ", warm-up"), last = groups[groups.length - 1];
    last?.text === text ? last.n++ : groups.push({ text, n: 1 });
  }
  return groups.map((g) => (g.n > 1 ? `${g.n} × (${g.text})` : g.text)).join("\n");
}
const volume = (w) => (w.exercises || []).flatMap((e) => e.sets || []).filter(working).reduce((sum, s) => sum + (s.weight_kg || 0) * (s.reps || 0), 0);
/** Pictures as [address, description, caption]. The client lets the page load them from Hevy's store only. */
function pictures(list) {
  if (!list.length) return false;
  const failed = () => h("p", { class: "muted" }, "The pictures could not be loaded here.");
  const shown = list.filter(([url]) => webLink(url)?.origin === "https://d2l9nsnmtah87f.cloudfront.net");
  const box = h("div", { class: "pics" }, shown.map(([url, alt, caption]) => {
    const image = h("img", { src: url, alt, referrerpolicy: "no-referrer" }), figure = h("figure", {}, image, caption && h("figcaption", {}, caption));
    image.addEventListener("error", () => {
      figure.remove();
      if (!box.firstChild) box.append(failed());
    });
    return figure;
  }));
  return shown.length ? box : failed();
}
function workout(w) {
  const open = state.open === w.id, kilos = volume(w), took = (new Date(w.end_time) - new Date(w.start_time)) / 1000, n = (w.exercises || []).reduce((sum, e) => sum + (e.sets || []).length, 0);
  return h("article", { class: "w" }, h("button", { "data-key": w.id, "aria-expanded": String(open), onclick: () => { state.open = open ? null : w.id; draw(w.id); } },
      h("span", {}, h("strong", {}, w.title || "Workout"), h("small", {}, [day(w.start_time, { weekday: "short", day: "numeric", month: "short" }), took > 0 && span(Math.round(took / 60) * 60), `${count((w.exercises || []).length, "exercise")}, ${count(n, "set")}`].filter(Boolean).join(" · "))),
      kilos > 0 && h("span", { class: "num" }, h("b", {}, num(kilos, 0)), " kg", h("small", {}, "lifted"))),
    open && h("div", { class: "ex" }, w.description && h("p", { class: "muted" }, w.description), pictures((w.media || []).map((m) => (m.type === "video" ? [m.thumbnail_url, `Video of ${w.title || "the workout"}`, "Video"] : [m.url, `Picture of ${w.title || "the workout"}`]))), (w.exercises || []).map((e) => h("div", {}, h("span", {}, e.title, e.notes && h("small", {}, e.notes)), h("span", { class: "sets", style: { "white-space": "pre-line" } }, sets(e.sets))))));
}
/** Line over time: points are [ISO date, value], oldest first. */
function chart(points, unit, name) {
  const W = Math.max(280, Math.min(1000, document.documentElement.clientWidth - 32)), H = 190, L = 44, R = 20, T = 26, B = 40;
  const xs = points.map(([d]) => new Date(d).getTime()), ys = points.map(([, v]) => v), top = Math.max(...ys), low = Math.min(...ys), pad = (top - low) * 0.12 || Math.abs(top) * 0.05 || 1;
  const x = (t) => (xs[0] === xs[xs.length - 1] ? (L + W - R) / 2 : L + ((t - xs[0]) / (xs[xs.length - 1] - xs[0])) * (W - L - R)), y = (v) => T + ((top + pad - v) / (top - low + 2 * pad)) * (H - T - B);
  const best = ys.indexOf(top), lastAt = ys.length - 1, anchor = (i) => (x(xs[i]) > W - 80 ? "end" : x(xs[i]) < L + 40 ? "start" : "middle");
  const mark = (i) => h("svg:text", { class: "v", x: x(xs[i]), y: y(ys[i]) + (i !== best && ys[i] < (top + low) / 2 ? 19 : -10), "text-anchor": anchor(i) }, `${num(ys[i])} ${unit}`);
  return h("figure", { class: "chart" }, h("svg:svg", { viewBox: `0 0 ${W} ${H}`, role: "img", "aria-label": `${name}: ${num(ys[0])} ${unit} on ${day(points[0][0])}, ${num(ys[lastAt])} ${unit} on ${day(points[lastAt][0])}, highest ${num(top)} ${unit}` },
    [low, top].map((v, i) => (i && low === top ? null : [h("svg:line", { class: "axis", x1: L, x2: W - R, y1: y(v), y2: y(v) }), h("svg:text", { x: L - 8, y: y(v) + 4, "text-anchor": "end" }, num(v))])),
    points.length > 1 && h("svg:polyline", { class: "line", points: xs.map((t, i) => `${x(t).toFixed(1)},${y(ys[i]).toFixed(1)}`).join(" ") }),
    points.length <= 60 && xs.map((t, i) => h("svg:circle", { class: "pt", cx: x(t), cy: y(ys[i]), r: 4 }, h("svg:title", {}, `${day(points[i][0])}: ${num(ys[i])} ${unit}`))),
    mark(best), lastAt !== best && Math.abs(x(xs[best]) - x(xs[lastAt])) > 70 && mark(lastAt),
    h("svg:text", { x: L, y: H - 4 }, day(points[0][0])), points.length > 1 && h("svg:text", { x: W - R, y: H - 4, "text-anchor": "end" }, day(points[lastAt][0]))));
}
function pickMetric(options) {
  const names = Object.keys(options);
  if (!names.includes(state.metric)) state.metric = names[0];
  return names.length > 1 && h("div", { class: "seg pick", role: "group", "aria-label": "Show" }, names.map((name) => h("button", { "aria-pressed": String(name === state.metric), "data-key": name, onclick: () => { state.metric = name; draw(name); } }, name)));
}
/** A row is a workout with its sets, or a single set from an older server. */
function history(entries, older) {
  const rows = entries.flatMap(({ sets, ...workout }) => (sets ? sets.map((s) => ({ ...workout, ...s })) : [workout]));
  const sessions = new Map();
  for (const s of rows) { const key = s.workout_id || s.workout_start_time; sessions.has(key) ? sessions.get(key).push(s) : sessions.set(key, [s]); }
  const list = [...sessions.values()].sort((a, b) => new Date(a[0].workout_start_time) - new Date(b[0].workout_start_time)), options = {};
  const add = (name, unit, value) => { const points = list.map((l) => [l[0].workout_start_time, Math.max(0, ...l.filter(working).map(value))]).filter(([d, v]) => v > 0 && !isNaN(new Date(d))); if (points.length) options[name] = { unit, points }; };
  add("Heaviest set", "kg", (s) => s.weight_kg || 0); add("Most reps", "reps", (s) => s.reps || 0); add("Longest", "min", (s) => (s.duration_seconds || 0) / 60); add("Farthest", "km", (s) => (s.distance_meters || 0) / 1000);
  const picker = pickMetric(options), chosen = options[state.metric];
  return [h("header", { class: "top" }, h("div", {}, h("h1", {}, "Exercise history"), h("span", { class: "muted" }, older ? `The latest ${list.length} of ${list.length + older} workouts` : count(list.length, "workout"))), picker || ""), chosen && chart(chosen.points, chosen.unit, state.metric),
    [...list].reverse().slice(0, state.shown).map((l) => h("div", { class: "ex w" }, h("div", { style: { border: "0" } }, h("span", {}, day(l[0].workout_start_time), h("small", {}, l[0].workout_title)), h("span", { class: "sets", style: { "white-space": "pre-line" } }, sets(l))))),
    list.length > state.shown && showMore(() => { state.shown += 25; draw(); })];
}
function measurements(rows) {
  const names = { weight_kg: ["Weight", "kg"], fat_percent: ["Body fat", "%"], lean_mass_kg: ["Lean mass", "kg"], waist: ["Waist", "cm"], chest_cm: ["Chest", "cm"], hips: ["Hips", "cm"], abdomen: ["Abdomen", "cm"], neck_cm: ["Neck", "cm"], shoulder_cm: ["Shoulders", "cm"],
    left_bicep_cm: ["Left biceps", "cm"], right_bicep_cm: ["Right biceps", "cm"], left_forearm_cm: ["Left forearm", "cm"], right_forearm_cm: ["Right forearm", "cm"], left_thigh: ["Left thigh", "cm"], right_thigh: ["Right thigh", "cm"], left_calf: ["Left calf", "cm"], right_calf: ["Right calf", "cm"] }, options = {}, sorted = [...rows].sort((a, b) => String(a.date).localeCompare(String(b.date)));
  for (const [key, [name, unit]] of Object.entries(names)) { const points = sorted.filter((r) => typeof r[key] === "number" && !isNaN(new Date(r.date || NaN))).map((r) => [r.date, r[key]]); if (points.length) options[name] = { unit, points }; }
  const picker = pickMetric(options), chosen = options[state.metric];
  const taken = sorted.filter((r) => r.picture_url).reverse();
  return [h("header", { class: "top" }, h("div", {}, h("h1", {}, "Body measurements"), h("span", { class: "muted" }, count(rows.length, "entry", "entries"))), picker || ""), chosen ? chart(chosen.points, chosen.unit, state.metric) : taken.length === 0 && h("p", { class: "note" }, "No values to show."),
    taken.length > 0 && h("button", { class: "btn", "data-key": "pictures", "aria-expanded": String(state.pictures), onclick: () => { state.pictures = !state.pictures; draw("pictures"); } }, state.pictures ? "Hide pictures" : `Show ${count(taken.length, "picture")}`),
    state.pictures && pictures(taken.map((r) => [r.picture_url, `Progress picture, ${day(r.date)}`, day(r.date)]))];
}
function draw(focus) {
  const d = state.data;
  if (!d) return;
  const list = d.workouts || (d.exercises ? [d] : d.workout ? [d.workout] : null), past = d.exercise_history, body = d.body_measurements;
  let nodes;
  if (past?.length) nodes = history(past, d.older_workouts);
  else if (body?.length) nodes = measurements(body);
  else if (list?.length) nodes = [list.length > 1 && h("header", { class: "top" }, h("div", {}, h("h1", {}, "Workouts"), h("span", { class: "muted" }, d.page_count > 1 ? `Page ${d.page} of ${d.page_count}` : `${list.length}`))), list.map(workout)];
  else nodes = [h("p", { class: "note" }, "Nothing recorded here yet.")];
  show(...nodes.flat(Infinity).filter(Boolean));
  focusOn(focus);
}
let width = 0;
addEventListener("resize", () => { if (width !== innerWidth) { width = innerWidth; if (state.metric) draw(); } });
start({ name: "training", result: (data) => { state.data = data; const only = data.exercises ? data : data.workout; if (only) state.open = only.id; draw(); }, redraw: () => draw() });
