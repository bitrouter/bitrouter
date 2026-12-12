const canvas = document.querySelector(".hero canvas"),
  ctx = canvas.getContext("2d"),
  hero = canvas.parentNode,
  reduce = matchMedia("(prefers-reduced-motion: reduce)"),
  dark = matchMedia("(prefers-color-scheme:dark)");
let w,
  h,
  cx,
  cy,
  s,
  small,
  ink,
  signal,
  bg,
  time = 0,
  playing = !reduce.matches,
  px = -1000,
  py = -1000,
  raf,
  last = 0;
const { sin, cos, PI } = Math,
  tau = 2 * PI;
function resize() {
  w = hero.clientWidth;
  h = hero.clientHeight;
  small = matchMedia("(max-width:740px)").matches;
  const d = Math.min(devicePixelRatio, 2);
  canvas.width = w * d;
  canvas.height = h * d;
  ctx.setTransform(d, 0, 0, d, 0, 0);
  const css = getComputedStyle(document.body);
  [ink, signal, bg] = ["ink", "signal", "bg"].map((k) =>
    css.getPropertyValue("--" + k).trim(),
  );
  cx = w * (small ? 0.5 : 0.811);
  cy = small ? h - w * 0.34 - 30 : h * 0.47;
  s = small ? w * 0.309 : Math.min(w * 0.17, h * 0.401);
  draw();
}
function path(points, color, opacity, dash = []) {
  ctx.strokeStyle = color;
  ctx.globalAlpha = opacity;
  ctx.setLineDash(dash);
  ctx.beginPath();
  points.forEach(([x, y]) => ctx.lineTo(x, y));
  ctx.stroke();
}
function box(x, y, r, color, a = 1) {
  ctx.globalAlpha = a;
  ctx.fillStyle = color;
  ctx.fillRect(Math.round(x - r / 2), Math.round(y - r / 2), r, r);
}
// Project the moving knot onto a character grid, keeping the brightest sample per cell.
function draw() {
  ctx.clearRect(0, 0, w, h);
  ctx.lineWidth = 0.8;
  const t = time,
    step = Math.max(4.2, s / 41),
    grid = new Map(),
    nodes = [];
  const point = (u, v, r) => {
    let k = 0.63 + 0.19 * cos(3 * u + 0.35 * t),
      a = 2 * u + 0.17 * sin(t * 0.34) - 0.45;
    let x = k * cos(a) + r * cos(v) * cos(a),
      y = k * sin(a) + r * cos(v) * sin(a),
      z = 0.39 * sin(3 * u + 0.35 * t) + r * sin(v);
    return [cx + s * (x + 0.19 * z), cy + s * (0.74 * y + 0.63 * z), z];
  };
  for (let i = 0; i < 420; i++) {
    let u = (i * tau) / 420;
    if (i % 35 === 0) nodes.push(point(u, 0, 0));
    for (let j = 0; j < 32; j++) {
      const v = (j * tau) / 32,
        [x, y, z] = point(u, v, 0.192 + 0.032 * sin(u * 5 + t * 0.72));
      const X = Math.round((x - cx) / step),
        Y = Math.round((y - cy) / step),
        key = Y * 500 + X;
      const val =
        0.44 + 0.29 * sin(v + u * 2) + 0.33 * z + 0.11 * cos(9 * u + v * 3 + t);
      if (!grid.has(key) || grid.get(key) < val) grid.set(key, val);
    }
  }
  ctx.font = step * 1.36 + "px Menlo,monospace";
  ctx.textBaseline = "middle";
  ctx.textAlign = "center";
  ctx.fillStyle = ink;
  for (const [key, value] of grid) {
    const j = Math.round(key / 500),
      i = key - j * 500,
      x = cx + i * step,
      y = cy + j * step;
    const power = Math.min(
      0.999,
      Math.max(0, value + 0.1 * sin(i * 76 + j * 37)),
    );
    ctx.globalAlpha = 0.37 + 0.63 * power;
    ctx.fillText("..:·+x*#%@"[Math.floor(power * 10)], x, y);
  }
  const ports = [
    [-0.84, -0.77],
    [0.83, -0.75],
    [0.96, 0.04],
    [0.59, 0.77],
    [-0.92, 0.63],
    [-0.45, 0.86],
  ];
  ports.forEach(([a, b]) => {
    const x = cx + a * s,
      y = cy + b * s;
    path(
      [
        [x - 4, y],
        [x + 4, y],
      ],
      ink,
      0.6,
    );
    path(
      [
        [x, y - 4],
        [x, y + 4],
      ],
      ink,
      0.6,
    );
    const near = nodes.reduce((p, q) =>
      Math.hypot(p[0] - x, p[1] - y) < Math.hypot(q[0] - x, q[1] - y) ? p : q,
    );
    path([[x, y], near], ink, 0.45, [2, 3]);
  });
  nodes.forEach(([x, y], i) => {
    let next = nodes[(i + 1) % nodes.length],
      hot = Math.hypot(x - px, y - py) < s * 0.52;
    path([[x, y], next], hot ? signal : ink, hot ? 1 : 0.55);
    if (hot)
      path(
        [
          [px, py],
          [x, y],
        ],
        signal,
        0.85,
        [3, 3],
      );
    if (i % 3 === 0 || hot) {
      let f = (t * 0.33 + i * 0.43) % 1;
      for (let j = 0; j < 6; j++) {
        let a = Math.max(0, f - j * 0.033);
        box(
          x + (next[0] - x) * a,
          y + (next[1] - y) * a,
          j ? 3 : 6,
          signal,
          1 - j * 0.15,
        );
      }
    }
    box(x, y, 10, bg);
    box(x, y, 7, hot || i % 3 === 1 ? signal : ink);
  });
  ctx.globalAlpha = 1;
}
function tick(now) {
  if (now - last >= 40) {
    time += Math.min(0.08, (now - last) / 1000);
    last = now;
    draw();
  }
  raf = requestAnimationFrame(tick);
}
function update() {
  cancelAnimationFrame(raf);
  if (playing && visible) raf = requestAnimationFrame(tick);
}
hero.onpointermove = (e) => {
  if (!playing) return;
  let r = canvas.getBoundingClientRect();
  px = e.clientX - r.left;
  py = e.clientY - r.top;
};
hero.onpointerleave = () => {
  px = py = -1000;
};
let visible = false;
new IntersectionObserver(([entry]) => {
  visible = entry.isIntersecting;
  update();
}).observe(hero);
reduce.onchange = () => {
  playing = !reduce.matches;
  update();
};
dark.onchange = resize;
new ResizeObserver(resize).observe(hero);
resize();
update();
