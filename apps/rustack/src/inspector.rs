//! Single-file embedded Web Inspector UI (`GET /_rustack/ui`).
//!
//! Zero external CDN dependencies, full-viewport-width (`w-full min-w-0`)
//! layout for inspecting live Stats, Prometheus Metrics, FinOps USD attribution,
//! IAM Audit & Least-Privilege Policy, Virtual Clock time-travel, AWS Physics
//! profiles, Chaos Faults, Hot Snapshots, and Request Recorder.

/// Embedded HTML5 Inspector page served at `GET /_rustack/ui`.
pub(crate) const INSPECTOR_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8"/>
<meta name="viewport" content="width=device-width, initial-scale=1"/>
<title>Rustack Simulation &amp; Chaos Inspector</title>
<style>
  :root {
    --bg: #0b0f14; --panel: #121821; --border: #232d3b;
    --text: #e5edf5; --muted: #8b9bb0; --accent: #38bdf8;
    --ok: #34d399; --warn: #fbbf24; --err: #f87171;
  }
  * { box-sizing: border-box; }
  body {
    margin: 0; padding: 16px 24px; width: 100%; min-width: 0;
    background: var(--bg); color: var(--text);
    font: 13px/1.45 -apple-system, BlinkMacSystemFont, "SF Pro Text", "Inter", system-ui, sans-serif;
  }
  header {
    display: flex; align-items: center; justify-content: space-between;
    padding-bottom: 12px; margin-bottom: 16px; border-bottom: 1px solid var(--border);
  }
  header h1 { margin: 0; font-size: 16px; font-weight: 600; letter-spacing: -0.01em; }
  .pill { display: inline-block; padding: 2px 8px; border-radius: 999px; font-size: 11px; background: #1e293b; color: var(--accent); margin-left: 8px; }
  .grid { display: grid; grid-template-columns: repeat(auto-fit, minmax(360px, 1fr)); gap: 14px; width: 100%; min-width: 0; }
  .card {
    background: var(--panel); border: 1px solid var(--border); border-radius: 8px;
    padding: 14px; min-width: 0; overflow: hidden;
  }
  .card h2 { margin: 0 0 10px 0; font-size: 13px; text-transform: uppercase; letter-spacing: 0.04em; color: var(--muted); display: flex; justify-content: space-between; align-items: center; }
  .row { display: flex; gap: 8px; flex-wrap: wrap; align-items: center; margin-bottom: 8px; }
  button, select, input {
    background: #1b2432; color: var(--text); border: 1px solid var(--border);
    border-radius: 5px; padding: 5px 10px; font-size: 12px; cursor: pointer;
  }
  button:hover { border-color: var(--accent); }
  pre {
    margin: 0; padding: 10px; background: #080b10; border-radius: 6px;
    overflow: auto; max-height: 240px; font: 11.5px/1.4 ui-monospace, "SF Mono", Menlo, monospace;
    color: #cbd5e1;
  }
  table { width: 100%; border-collapse: collapse; font-size: 12px; }
  th, td { text-align: left; padding: 5px 6px; border-bottom: 1px solid var(--border); }
  th { color: var(--muted); font-weight: 500; }
  .num { text-align: right; font-variant-numeric: tabular-nums; }
  .ok { color: var(--ok); } .warn { color: var(--warn); } .err { color: var(--err); }
</style>
</head>
<body>
<header>
  <div>
    <h1>Rustack Simulation &amp; Chaos Inspector <span id="ver" class="pill">loading...</span></h1>
  </div>
  <div class="row" style="margin:0">
    <input id="token" type="password" placeholder="Admin Token (optional)" style="width:180px"/>
    <button onclick="refreshAll()">Refresh</button>
    <button onclick="post('/_rustack/admin/reset', {})" style="color:var(--err)">Reset All</button>
  </div>
</header>

<div class="grid">
  <section class="card">
    <h2>Runtime Stats</h2>
    <pre id="stats">Loading...</pre>
  </section>

  <section class="card">
    <h2>Virtual Clock <span id="clock-status" class="pill">live</span></h2>
    <div class="row">
      <button onclick="post('/_rustack/clock/advance', {seconds: 3600})">+1h</button>
      <button onclick="post('/_rustack/clock/advance', {seconds: 86400})">+24h</button>
      <button onclick="post('/_rustack/clock/advance', {seconds: 86400, reapTtl: true})">+24h + Reap TTL</button>
      <button onclick="post('/_rustack/clock/freeze', {})">Freeze</button>
      <button onclick="post('/_rustack/clock/resume', {})">Resume</button>
      <button onclick="post('/_rustack/clock/reset', {})">Reset</button>
    </div>
    <pre id="clock">Loading...</pre>
  </section>

  <section class="card">
    <h2>AWS Physics Engine</h2>
    <div class="row">
      <button onclick="put('/_rustack/physics', {profile: 'instant'})">Instant</button>
      <button onclick="put('/_rustack/physics', {profile: 'aws_realistic'})">AWS Realistic</button>
      <button onclick="put('/_rustack/physics', {profile: 'aws_stressed'})">AWS Stressed</button>
    </div>
    <pre id="physics">Loading...</pre>
  </section>

  <section class="card">
    <h2>FinOps AWS Cost Attribution (USD) <button onclick="post('/_rustack/finops/reset', {})">Reset</button></h2>
    <pre id="finops">Loading...</pre>
  </section>

  <section class="card">
    <h2>IAM Policy Audit &amp; Least Privilege</h2>
    <div class="row">
      <button onclick="put('/_rustack/iam/mode', {mode: 'off'})">Off</button>
      <button onclick="put('/_rustack/iam/mode', {mode: 'audit'})">Audit</button>
      <button onclick="put('/_rustack/iam/mode', {mode: 'enforce'})">Enforce</button>
    </div>
    <pre id="iam">Loading...</pre>
  </section>

  <section class="card">
    <h2>Hot Snapshots &amp; Chaos Faults</h2>
    <div class="row">
      <input id="snap-name" value="baseline" style="width:120px"/>
      <button onclick="snapAction('take')">Take Hot Snapshot</button>
      <button onclick="snapAction('restore')">Restore</button>
    </div>
    <pre id="faults">Loading...</pre>
  </section>
</div>

<section class="card" style="margin-top:14px">
  <h2>Request Recorder <div class="row" style="margin:0"><button onclick="post('/_rustack/recorder', {enabled: true})">Start</button><button onclick="post('/_rustack/recorder', {enabled: false})">Stop</button><button onclick="del('/_rustack/recorder')">Clear</button></div></h2>
  <pre id="recorder">Loading...</pre>
</section>

<script>
function headers() {
  const h = {'Content-Type': 'application/json'};
  const t = document.getElementById('token').value.trim();
  if (t) h['X-Rustack-Admin-Token'] = t;
  return h;
}
async function getJson(url) {
  const r = await fetch(url, {headers: headers()});
  return r.json();
}
async function post(url, body) {
  await fetch(url, {method: 'POST', headers: headers(), body: JSON.stringify(body)});
  refreshAll();
}
async function put(url, body) {
  await fetch(url, {method: 'PUT', headers: headers(), body: JSON.stringify(body)});
  refreshAll();
}
async function del(url) {
  await fetch(url, {method: 'DELETE', headers: headers()});
  refreshAll();
}
function snapAction(act) {
  const name = encodeURIComponent(document.getElementById('snap-name').value.trim() || 'baseline');
  post(`/_rustack/snapshots/hot/${name}/${act}`, {});
}
async function refreshAll() {
  const endpoints = [
    ['stats', '/_rustack/admin/stats'],
    ['clock', '/_rustack/clock'],
    ['physics', '/_rustack/physics'],
    ['finops', '/_rustack/finops/report'],
    ['iam', '/_rustack/iam/audit'],
    ['faults', '/_rustack/faults'],
    ['recorder', '/_rustack/recorder?limit=25'],
  ];
  await Promise.all(endpoints.map(async ([id, url]) => {
    try {
      const data = await getJson(url);
      if (id === 'stats' && data.version) document.getElementById('ver').textContent = 'v' + data.version;
      if (id === 'clock') document.getElementById('clock-status').textContent = data.frozen ? 'frozen' : 'running';
      document.getElementById(id).textContent = JSON.stringify(data, null, 2);
    } catch (e) {
      document.getElementById(id).textContent = 'Error: ' + e;
    }
  }));
}
refreshAll();
setInterval(refreshAll, 5000);
</script>
</body>
</html>
"#;
