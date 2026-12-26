//! Single-file embedded Web Inspector UI (`GET /_rustack/ui`).
//!
//! Zero external CDN dependencies, full-viewport-width (`w-full min-w-0`)
//! engineering workbench featuring:
//! - Live Benchmark Validity Guard banner (Tokio stall, FDs, memory governor)
//! - Inline SVG real-time time-series sparklines (QPS, P99 latency, throttles)
//! - Interactive Chaos 3.0 & Async-Mesh Fault Authoring form (waveforms, post-execution, cascading)
//! - Chaos Resilience Scorecard & Bedrock 2.0 / AWS FIS Studio panels
//! - Virtual Clock time-travel, AWS Physics & Dedicated Hot Partitions panel
//! - Hot Snapshot Manager + Live State Diff Viewer (`/{a}/diff/{b}`)
//! - Interactive Data Browser (DynamoDB tables/items, S3 buckets/objects, SQS queues)
//! - FinOps USD Attribution + What-If AWS Bill Optimizer
//! - IAM Audit + Least-Privilege Policy Copy + Distributed Trace & Namespace browser
//! - Well-Architected Diagnostic Report + One-click `.rustack-repro` Export

/// Embedded HTML5 Inspector workbench served at `GET /_rustack/ui`.
pub(crate) const INSPECTOR_HTML: &str = r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8"/>
<meta name="viewport" content="width=device-width, initial-scale=1"/>
<title>Rustack v8.0 Digital Twin, Data Browser &amp; Chaos Studio 5.0</title>
<style>
  :root {
    --bg: #090d12; --panel: #111722; --panel-2: #161f2e; --border: #233044;
    --text: #e6eef8; --muted: #8b9db5; --accent: #38bdf8;
    --ok: #34d399; --warn: #fbbf24; --err: #f87171;
  }
  * { box-sizing: border-box; }
  body {
    margin: 0; padding: 14px 20px; width: 100%; min-width: 0;
    background: var(--bg); color: var(--text);
    font: 13px/1.45 -apple-system, BlinkMacSystemFont, "SF Pro Text", "Inter", system-ui, sans-serif;
  }
  header {
    display: flex; align-items: center; justify-content: space-between; flex-wrap: wrap; gap: 10px;
    padding-bottom: 10px; margin-bottom: 12px; border-bottom: 1px solid var(--border);
  }
  header h1 { margin: 0; font-size: 16px; font-weight: 600; letter-spacing: -0.01em; }
  .pill { display: inline-block; padding: 2px 8px; border-radius: 999px; font-size: 11px; font-weight: 600; background: #1c2839; color: var(--accent); margin-left: 6px; }
  .pill-ok { background: rgba(52, 211, 153, 0.16); color: var(--ok); }
  .pill-err { background: rgba(248, 113, 113, 0.18); color: var(--err); }
  .pill-warn { background: rgba(251, 191, 36, 0.16); color: var(--warn); }
  .banner {
    display: flex; align-items: center; justify-content: space-between; flex-wrap: wrap; gap: 12px;
    background: var(--panel); border: 1px solid var(--border); border-radius: 8px;
    padding: 10px 14px; margin-bottom: 12px; width: 100%; min-width: 0;
  }
  .kpi-strip { display: grid; grid-template-columns: repeat(auto-fit, minmax(175px, 1fr)); gap: 10px; margin-bottom: 12px; width: 100%; }
  .kpi { background: var(--panel); border: 1px solid var(--border); border-radius: 8px; padding: 10px 12px; }
  .kpi .label { font-size: 11px; color: var(--muted); text-transform: uppercase; letter-spacing: 0.04em; }
  .kpi .val { font-size: 19px; font-weight: 600; margin-top: 2px; font-variant-numeric: tabular-nums; }
  .grid { display: grid; grid-template-columns: repeat(auto-fit, minmax(380px, 1fr)); gap: 12px; width: 100%; min-width: 0; }
  .card { background: var(--panel); border: 1px solid var(--border); border-radius: 8px; padding: 12px 14px; min-width: 0; overflow: hidden; }
  .card h2 {
    margin: 0 0 8px 0; font-size: 12px; text-transform: uppercase; letter-spacing: 0.05em;
    color: var(--muted); display: flex; justify-content: space-between; align-items: center; gap: 8px;
  }
  .row { display: flex; gap: 6px; flex-wrap: wrap; align-items: center; margin-bottom: 8px; }
  button, select, input {
    background: var(--panel-2); color: var(--text); border: 1px solid var(--border);
    border-radius: 5px; padding: 4px 9px; font-size: 12px;
  }
  button { cursor: pointer; }
  button:hover { border-color: var(--accent); }
  button.active { border-color: var(--accent); color: var(--accent); }
  pre {
    margin: 0; padding: 9px; background: #070a0f; border: 1px solid #182230; border-radius: 6px;
    overflow: auto; max-height: 220px; font: 11.5px/1.4 ui-monospace, "SF Mono", Menlo, monospace; color: #cbd5e1;
  }
  table { width: 100%; border-collapse: collapse; font-size: 12px; }
  th, td { text-align: left; padding: 4px 6px; border-bottom: 1px solid var(--border); }
  th { color: var(--muted); font-weight: 500; }
  .num { text-align: right; font-variant-numeric: tabular-nums; }
  svg.spark { width: 100%; height: 74px; background: #070a0f; border: 1px solid #182230; border-radius: 6px; display: block; }
  .ok { color: var(--ok); } .warn { color: var(--warn); } .err { color: var(--err); }
</style>
</head>
<body>
<header>
  <div>
    <h1>Rustack v8.0 Digital Twin, Data Browser &amp; Chaos Studio 5.0 <span id="ver" class="pill">loading...</span></h1>
  </div>
  <div class="row" style="margin:0">
    <input id="token" type="password" placeholder="Admin / Read-Only Token" style="width:170px"/>
    <button onclick="exportRepro()">Export .rustack-repro</button>
    <button onclick="refreshAll()">Refresh</button>
    <button onclick="post('/_rustack/admin/reset', {})" style="color:var(--err)">Reset All</button>
  </div>
</header>

<div class="banner">
  <div>
    <strong>Benchmark Validity Guard:</strong>
    <span id="guard-badge" class="pill pill-ok">VALID</span>
    <span id="guard-meta" style="color:var(--muted);margin-left:8px;font-size:12px">loading...</span>
  </div>
  <div id="mem-meta" style="color:var(--muted);font-size:12px">Memory Governor: —</div>
</div>

<div class="kpi-strip">
  <div class="kpi"><div class="label">Total Requests</div><div id="kpi-reqs" class="val">0</div></div>
  <div class="kpi"><div class="label">Live QPS</div><div id="kpi-qps" class="val">0.0</div></div>
  <div class="kpi"><div class="label">Simulated Throttles</div><div id="kpi-thr" class="val warn">0</div></div>
  <div class="kpi"><div class="label">Stale Reads (Lag)</div><div id="kpi-stale" class="val">0</div></div>
  <div class="kpi"><div class="label">Projected 30d USD</div><div id="kpi-usd" class="val ok">USD 0.00</div></div>
  <div class="kpi"><div class="label">Internal Overloads</div><div id="kpi-ov" class="val">0</div></div>
</div>

<div class="grid">
  <section class="card">
    <h2>Live QPS &amp; Latency Trend (SVG) <span class="pill" id="chart-hint">2s poll</span></h2>
    <svg id="qps-chart" class="spark" viewBox="0 0 400 74" preserveAspectRatio="none"></svg>
    <div style="margin-top:8px;overflow:auto;max-height:170px">
      <table>
        <thead><tr><th>Service</th><th>Operation</th><th class="num">Total</th><th class="num">P50 us</th><th class="num">P99 us</th><th class="num">Throttled</th></tr></thead>
        <tbody id="ops-body"></tbody>
      </table>
    </div>
  </section>

  <section class="card">
    <h2>Interactive Chaos 5.0, Concurrency &amp; Async-Mesh Injector <button onclick="del('/_rustack/faults')">Clear Faults</button></h2>
    <div class="row">
      <select id="f-svc">
        <option value="dynamodb">dynamodb</option><option value="s3">s3</option>
        <option value="sqs">sqs</option><option value="events">events</option>
        <option value="lambda">lambda</option><option value="kms">kms</option>
        <option value="cognito-idp">cognito-idp</option><option value="cognito-identity">cognito-identity</option>
        <option value="apigateway">apigateway</option><option value="xray">xray</option>
        <option value="route53">route53</option>
        <option value="firehose">firehose</option><option value="pipes">pipes</option>
        <option value="appconfig">appconfig</option>
        <option value="bedrock-runtime">bedrock-runtime</option>
        <option value="bedrock-agent-runtime">bedrock-agent-runtime</option>
        <option value="tcp">tcp (L4)</option>
        <option value="*">* (all)</option>
      </select>
      <input id="f-op" placeholder="Operation (e.g. GetObject)" style="width:130px"/>
      <input id="f-res" placeholder="Table / Bucket / ARN" style="width:120px"/>
      <input id="f-az" placeholder="AZ / Region" style="width:90px"/>
    </div>
    <div class="row">
      <select id="f-type">
        <option value="error">Error (503/400)</option>
        <option value="delay">Delay (ms)</option>
        <option value="barrierRace">BarrierRace (parties)</option>
        <option value="credentialExpiry">CredentialExpiry (400)</option>
        <option value="metastableOverload">MetastableOverload (concurrency)</option>
        <option value="staleConnectionReset">StaleConnectionReset (nth req)</option>
        <option value="regionReadOnly">RegionReadOnly</option>
        <option value="regionBlackout">RegionBlackout</option>
        <option value="bandwidthThrottle">BandwidthThrottle (B/s)</option>
        <option value="staleRead">StaleRead (ms)</option>
        <option value="clockSkew">ClockSkew (sec)</option>
        <option value="sqsReorder">SqsReorder</option>
        <option value="dependencyOutage">DependencyOutage</option>
        <option value="poisonPill">PoisonPill</option>
        <option value="sqsLeaseExpiryRace">SqsLeaseExpiryRace</option>
        <option value="tcpReset">TCP Reset</option>
        <option value="requestBodyReset">RequestBodyReset</option>
        <option value="acceptReset">AcceptReset (L4)</option>
        <option value="blackhole">Blackhole (ms)</option>
        <option value="truncateBody">TruncateBody (bytes)</option>
        <option value="corruptBody">CorruptBody (offset)</option>
        <option value="partialBatch">PartialBatch (count)</option>
        <option value="sqsDuplicate">SqsDuplicate (copies)</option>
        <option value="eventBridgeDrop">EventBridgeDrop</option>
        <option value="lambdaColdStart">LambdaColdStart (ms)</option>
        <option value="lambdaThrottle429">LambdaThrottle429</option>
      </select>
      <select id="f-phase">
        <option value="preExecution">preExecution</option>
        <option value="postExecution">postExecution</option>
      </select>
      <select id="f-wave">
        <option value="constant">constant</option>
        <option value="rampUp">rampUp</option>
        <option value="sawtooth">sawtooth</option>
        <option value="spike">spike</option>
      </select>
      <input id="f-val" value="250" style="width:70px"/>
      <input id="f-prob" value="1.0" placeholder="Prob" style="width:50px"/>
      <button onclick="addChaosRule()">Inject Rule</button>
    </div>
    <pre id="faults">Loading...</pre>
  </section>

  <section class="card">
    <h2>Chaos Resilience Scorecard
      <span>
        <span id="score-pill" class="pill pill-ok">100</span>
        <button onclick="post('/_rustack/chaos/scorecard/reset', {})">Reset Scorecard</button>
      </span>
    </h2>
    <pre id="scorecard">Loading...</pre>
  </section>

  <section class="card">
    <h2>Bedrock 2.0 Studio &amp; AWS FIS Experiments
      <button onclick="del('/_rustack/bedrock/rules')">Clear Bedrock Rules</button>
    </h2>
    <pre id="bedrock-fis">Loading...</pre>
  </section>

  <section class="card">
    <h2>Live X-Ray Service Dependency Graph (SVG) <span id="xray-nodes-pill" class="pill">0 nodes</span></h2>
    <svg id="xray-graph" class="spark" style="height:140px" viewBox="0 0 440 140"></svg>
  </section>

  <section class="card">
    <h2>Route 53 Failover, X-Ray, Mesh &amp; RAG Telemetry</h2>
    <pre id="mesh-stats">Loading...</pre>
  </section>

  <section class="card">
    <h2>AWS Physics &amp; Hot Partitions <span id="phys-pill" class="pill">instant</span></h2>
    <div class="row">
      <button onclick="put('/_rustack/physics', {profile: 'instant'})">Instant</button>
      <button onclick="put('/_rustack/physics', {profile: 'aws_realistic'})">AWS Realistic</button>
      <button onclick="put('/_rustack/physics', {profile: 'aws_stressed'})">AWS Stressed</button>
      <button onclick="post('/_rustack/physics/reset', {})">Reset Buckets</button>
    </div>
    <pre id="physics">Loading...</pre>
  </section>

  <section class="card">
    <h2>Virtual Clock, Hot Snapshots &amp; State Diff <span id="clock-status" class="pill">live</span></h2>
    <div class="row">
      <button onclick="post('/_rustack/clock/advance', {seconds: 3600})">+1h</button>
      <button onclick="post('/_rustack/clock/advance', {seconds: 86400, reapTtl: true})">+24h + TTL</button>
      <button onclick="post('/_rustack/clock/freeze', {})">Freeze</button>
      <button onclick="post('/_rustack/clock/resume', {})">Resume</button>
      <button onclick="post('/_rustack/clock/reset', {})">Reset</button>
    </div>
    <div class="row">
      <input id="snap-name" value="baseline" style="width:95px"/>
      <button onclick="snapAction('take')">Take</button>
      <button onclick="snapAction('restore')">Restore</button>
      <input id="snap-to" value="after" style="width:85px"/>
      <button onclick="diffSnapshots()">Diff A -&gt; B</button>
    </div>
    <pre id="clock">Loading...</pre>
  </section>

  <section class="card">
    <h2>FinOps USD Attribution &amp; What-If AWS Bill Optimizer</h2>
    <div class="row">
      <button onclick="post('/_rustack/finops/baseline', {label: 'ui-baseline'})">Save Baseline</button>
      <button onclick="post('/_rustack/finops/reset', {})">Reset FinOps</button>
    </div>
    <pre id="finops">Loading...</pre>
  </section>

  <section class="card">
    <h2>Well-Architected Findings &amp; IAM Least-Privilege</h2>
    <div class="row">
      <button onclick="put('/_rustack/iam/mode', {mode: 'off'})">IAM Off</button>
      <button onclick="put('/_rustack/iam/mode', {mode: 'audit'})">IAM Audit</button>
      <button onclick="put('/_rustack/iam/mode', {mode: 'enforce'})">IAM Enforce</button>
      <button onclick="copyLeastPriv()">Copy Least-Privilege JSON</button>
    </div>
    <pre id="wa-report">Loading...</pre>
  </section>

  <section class="card" style="grid-column: 1 / -1">
    <h2>Interactive Data Browser (DynamoDB / S3 / SQS)
      <span>
        <button id="tab-ddb" class="active" onclick="setBrowseTab('dynamodb')">DynamoDB</button>
        <button id="tab-s3" onclick="setBrowseTab('s3')">S3</button>
        <button id="tab-sqs" onclick="setBrowseTab('sqs')">SQS</button>
        <input id="browse-target" placeholder="Table or Bucket name (optional)" style="width:190px"/>
        <button onclick="refreshBrowse()">Inspect</button>
      </span>
    </h2>
    <pre id="browse-out">Loading...</pre>
  </section>

  <section class="card" style="grid-column: 1 / -1">
    <h2>Distributed Traces (W3C / X-Ray) &amp; Isolated Namespaces
      <span>
        <button onclick="post('/_rustack/recorder', {enabled: true})">Enable Recorder</button>
        <button onclick="post('/_rustack/recorder', {enabled: false})">Pause Recorder</button>
        <button onclick="del('/_rustack/traces')">Clear Traces</button>
      </span>
    </h2>
    <pre id="traces">Loading...</pre>
  </section>
</div>

<script>
const qpsHist = [];
let lastReqs = null, lastTs = null, lastIam = null, browseTab = 'dynamodb', lastDiff = null;
function headers() {
  const h = {'Content-Type': 'application/json'};
  const t = document.getElementById('token').value.trim();
  if (t) h['X-Rustack-Admin-Token'] = t;
  return h;
}
async function getJson(path) {
  const r = await fetch(path, {headers: headers()});
  if (!r.ok) return {status: r.status, error: await r.text()};
  return r.json();
}
async function post(path, body) {
  await fetch(path, {method: 'POST', headers: headers(), body: JSON.stringify(body)});
  await refreshAll();
}
async function put(path, body) {
  await fetch(path, {method: 'PUT', headers: headers(), body: JSON.stringify(body)});
  await refreshAll();
}
async function del(path) {
  await fetch(path, {method: 'DELETE', headers: headers()});
  await refreshAll();
}
async function snapAction(act) {
  const name = encodeURIComponent(document.getElementById('snap-name').value || 'baseline');
  await post(`/_rustack/snapshots/hot/${name}/${act}`, {});
}
async function diffSnapshots() {
  const a = encodeURIComponent(document.getElementById('snap-name').value || 'baseline');
  const b = encodeURIComponent(document.getElementById('snap-to').value || 'after');
  lastDiff = await getJson(`/_rustack/snapshots/hot/${a}/diff/${b}`);
  await refreshAll();
}
function setBrowseTab(tab) {
  browseTab = tab;
  ['dynamodb', 's3', 'sqs'].forEach(t => {
    const id = t === 'dynamodb' ? 'tab-ddb' : (t === 's3' ? 'tab-s3' : 'tab-sqs');
    document.getElementById(id).className = (t === tab) ? 'active' : '';
  });
  refreshBrowse();
}
async function refreshBrowse() {
  const target = document.getElementById('browse-target').value.trim();
  let path = `/_rustack/browse/${browseTab}`;
  if (target && browseTab !== 'sqs') path += `/${encodeURIComponent(target)}`;
  const data = await getJson(path);
  document.getElementById('browse-out').textContent = JSON.stringify(data, null, 2);
}
async function addChaosRule() {
  const svc = document.getElementById('f-svc').value;
  const op = document.getElementById('f-op').value.trim() || null;
  const res = document.getElementById('f-res').value.trim() || null;
  const az = document.getElementById('f-az').value.trim() || null;
  const typ = document.getElementById('f-type').value;
  const phase = document.getElementById('f-phase').value;
  const wave = document.getElementById('f-wave').value;
  const num = Number(document.getElementById('f-val').value || 100);
  const prob = Number(document.getElementById('f-prob').value || 1.0);
  let action = {type: typ};
  if (typ === 'error') action = {type: 'error', code: svc === 's3' ? 'SlowDown' : 'InternalServerError', statusCode: 503};
  else if (typ === 'delay') action = {type: 'delay', delayMs: num};
  else if (typ === 'barrierRace') action = {type: 'barrierRace', parties: Math.max(2, num), timeoutMs: 2000};
  else if (typ === 'credentialExpiry') action = {type: 'credentialExpiry', message: 'Injected expired security token'};
  else if (typ === 'metastableOverload') action = {type: 'metastableOverload', concurrencyThreshold: Math.max(2, num), recoveryThreshold: 1, baseDelayMs: 50, shedProbability: prob};
  else if (typ === 'staleConnectionReset') action = {type: 'staleConnectionReset', afterRequests: Math.max(2, num)};
  else if (typ === 'regionReadOnly') action = {type: 'regionReadOnly', region: az || 'us-east-1'};
  else if (typ === 'regionBlackout') action = {type: 'regionBlackout', region: az || 'us-east-1'};
  else if (typ === 'bandwidthThrottle') action = {type: 'bandwidthThrottle', bytesPerSec: Math.max(1024, num)};
  else if (typ === 'staleRead') action = {type: 'staleRead', lagMs: Math.max(100, num)};
  else if (typ === 'clockSkew') action = {type: 'clockSkew', driftSeconds: Math.max(301, num)};
  else if (typ === 'dependencyOutage') action = {type: 'dependencyOutage', dependency: svc === '*' ? 'kms' : svc, code: 'DependencyFailureException'};
  else if (typ === 'poisonPill') action = {type: 'poisonPill', corruptBody: '{"corrupted":true,"poison":1'};
  else if (typ === 'blackhole') action = {type: 'blackhole', durationMs: num};
  else if (typ === 'truncateBody') action = {type: 'truncateBody', afterBytes: num};
  else if (typ === 'corruptBody') action = {type: 'corruptBody', offset: num};
  else if (typ === 'partialBatch') action = {type: 'partialBatch', unprocessedCount: num};
  else if (typ === 'sqsDuplicate') action = {type: 'sqsDuplicate', copies: Math.max(2, num)};
  else if (typ === 'lambdaColdStart') action = {type: 'lambdaColdStart', delayMs: num};
  let waveform = null;
  if (wave === 'rampUp') waveform = {type: 'rampUp', startProbability: 0.0, endProbability: prob, durationMs: 30000};
  else if (wave === 'sawtooth') waveform = {type: 'sawtooth', minProbability: 0.0, maxProbability: prob, periodMs: 15000};
  else if (wave === 'spike') waveform = {type: 'spike', baseProbability: 0.0, spikeProbability: prob, periodMs: 20000, spikeDurationMs: 4000};
  await post('/_rustack/faults', {service: svc, operation: op, resource: res, az: az, phase, probability: prob, waveform, action});
}
async function exportRepro() {
  const bundle = await getJson('/_rustack/repro/export');
  const blob = new Blob([JSON.stringify(bundle, null, 2)], {type: 'application/json'});
  const a = document.createElement('a');
  a.href = URL.createObjectURL(blob);
  a.download = `rustack-repro-${Date.now()}.json`;
  a.click();
}
async function copyLeastPriv() {
  if (lastIam && lastIam.leastPrivilegePolicy && navigator.clipboard) {
    await navigator.clipboard.writeText(JSON.stringify(lastIam.leastPrivilegePolicy, null, 2));
  }
}
function renderSpark(values) {
  const svg = document.getElementById('qps-chart');
  if (!values.length) { svg.innerHTML = ''; return; }
  const max = Math.max(1, ...values);
  const pts = values.map((v, i) => {
    const x = values.length === 1 ? 400 : (i / (values.length - 1)) * 400;
    const y = 68 - (v / max) * 60;
    return `${x.toFixed(1)},${y.toFixed(1)}`;
  }).join(' ');
  svg.innerHTML = `<polyline fill="none" stroke="#38bdf8" stroke-width="2" points="${pts}" />`;
}
function renderXRayGraph(graph) {
  const svg = document.getElementById('xray-graph');
  const services = (graph && graph.Services) ? graph.Services : [];
  document.getElementById('xray-nodes-pill').textContent = `${services.length} nodes`;
  if (!services.length) {
    svg.innerHTML = '<text x="14" y="74" fill="#8b9db5" font-size="11">Send AWS traffic or X-Ray segments to populate the live dependency graph.</text>';
    return;
  }
  const byId = {};
  const cx = 220, cy = 70, rx = 165, ry = 46;
  services.forEach((s, idx) => {
    const angle = (idx / Math.max(1, services.length)) * Math.PI * 2 - Math.PI / 2;
    const x = services.length === 1 ? cx : cx + rx * Math.cos(angle);
    const y = services.length === 1 ? cy : cy + ry * Math.sin(angle);
    byId[s.ReferenceId] = {x, y, svc: s};
  });
  let html = '';
  services.forEach(s => {
    const src = byId[s.ReferenceId];
    (s.Edges || []).forEach(e => {
      const dst = byId[e.ReferenceId];
      if (!dst) return;
      const faults = e.SummaryStatistics && e.SummaryStatistics.FaultStatistics ? e.SummaryStatistics.FaultStatistics.TotalCount : 0;
      const stroke = faults > 0 ? '#f87171' : '#38bdf8';
      html += `<line x1="${src.x.toFixed(1)}" y1="${src.y.toFixed(1)}" x2="${dst.x.toFixed(1)}" y2="${dst.y.toFixed(1)}" stroke="${stroke}" stroke-width="1.5" stroke-opacity="0.7"/>`;
    });
  });
  services.forEach(s => {
    const p = byId[s.ReferenceId];
    const faults = s.SummaryStatistics && s.SummaryStatistics.FaultStatistics ? s.SummaryStatistics.FaultStatistics.TotalCount : 0;
    const fill = faults > 0 ? '#7f1d1d' : '#16253b';
    const border = faults > 0 ? '#f87171' : '#34d399';
    const label = (s.Name || 'svc').slice(0, 14);
    html += `<rect x="${(p.x - 42).toFixed(1)}" y="${(p.y - 12).toFixed(1)}" width="84" height="24" rx="5" fill="${fill}" stroke="${border}" stroke-width="1.2"/>`;
    html += `<text x="${p.x.toFixed(1)}" y="${(p.y + 4).toFixed(1)}" text-anchor="middle" fill="#e6eef8" font-size="10">${label}</text>`;
  });
  svg.innerHTML = html;
}
async function refreshAll() {
  const [health, guard, metrics, clock, physics, hotParts, finops, whatIf, iam, faults, scorecard, bedrock, fis, adminStats, xrayGraph, wa, traces, ns, snaps] = await Promise.all([
    getJson('/_health/ready'),
    getJson('/_rustack/health/guard'),
    getJson('/_rustack/metrics/json'),
    getJson('/_rustack/clock'),
    getJson('/_rustack/physics'),
    getJson('/_rustack/physics/hot-partitions?limit=16'),
    getJson('/_rustack/finops/report'),
    getJson('/_rustack/finops/what-if'),
    getJson('/_rustack/iam/audit'),
    getJson('/_rustack/faults'),
    getJson('/_rustack/chaos/scorecard'),
    getJson('/_rustack/bedrock/rules'),
    getJson('/experiments'),
    getJson('/_rustack/admin/stats'),
    getJson('/_rustack/xray/service-graph'),
    getJson('/_rustack/report/well-architected'),
    getJson('/_rustack/traces?limit=25'),
    getJson('/_rustack/namespaces'),
    getJson('/_rustack/snapshots/hot'),
  ]);
  lastIam = iam;
  document.getElementById('ver').textContent = health.version ? `v${health.version}` : 'offline';
  const gb = document.getElementById('guard-badge');
  gb.textContent = guard.benchmarkDistorted ? 'DISTORTED' : 'VALID';
  gb.className = 'pill ' + (guard.benchmarkDistorted ? 'pill-err' : 'pill-ok');
  document.getElementById('guard-meta').textContent =
    `stall=${guard.schedulerStallUs || 0}us (max ${guard.maxSchedulerStallUs || 0}us) · fds=${guard.openFds || 0}` +
    (guard.reasons && guard.reasons.length ? ` · ${guard.reasons.join(', ')}` : '');
  const mg = guard.memoryGovernor || {};
  document.getElementById('mem-meta').textContent =
    `Memory Governor: ${((mg.usedBytes || 0) / 1048576).toFixed(1)} / ${((mg.limitBytes || 0) / 1048576).toFixed(0)} MiB (spills=${mg.spillEvents || 0})`;

  const now = performance.now();
  const reqs = metrics.totalRequests || 0;
  let qps = 0;
  if (lastReqs !== null && lastTs !== null && now > lastTs) {
    qps = Math.max(0, (reqs - lastReqs) / ((now - lastTs) / 1000));
  }
  lastReqs = reqs; lastTs = now;
  qpsHist.push(qps); if (qpsHist.length > 40) qpsHist.shift();
  renderSpark(qpsHist);

  document.getElementById('kpi-reqs').textContent = reqs.toLocaleString();
  document.getElementById('kpi-qps').textContent = qps.toFixed(1);
  document.getElementById('kpi-thr').textContent = (physics.throttledTotal || 0).toLocaleString();
  document.getElementById('kpi-stale').textContent = (physics.staleReadsTotal || 0).toLocaleString();
  document.getElementById('kpi-usd').textContent = `USD ${(finops.projectedMonthlyUsd || 0).toFixed(2)}`;
  document.getElementById('kpi-ov').textContent = (metrics.internalOverloadTotal || 0).toLocaleString();

  document.getElementById('clock-status').textContent = clock.frozen ? 'frozen' : (clock.offsetMs ? `+${clock.offsetMs}ms` : 'live');
  document.getElementById('phys-pill').textContent = physics.config ? physics.config.profile : 'instant';
  document.getElementById('clock').textContent = JSON.stringify({
    clock, snapshots: snaps.snapshots || [], lastDiff,
  }, null, 2);
  document.getElementById('physics').textContent = JSON.stringify({
    active: physics.active, throttledTotal: physics.throttledTotal, staleReadsTotal: physics.staleReadsTotal,
    hotPartitions: hotParts.hotPartitions || physics.topHotPartitions || [],
  }, null, 2);
  document.getElementById('finops').textContent = JSON.stringify({
    projectedMonthlyUsd: finops.projectedMonthlyUsd, monthlyStorageUsd: finops.monthlyStorageUsd,
    finopsDiff: wa.finopsDiff || null, whatIfScenarios: whatIf.scenarios || [],
  }, null, 2);
  document.getElementById('faults').textContent = JSON.stringify(faults, null, 2);
  const scoreVal = typeof scorecard.resilienceScore === 'number' ? scorecard.resilienceScore.toFixed(1) : '—';
  const sp = document.getElementById('score-pill');
  sp.textContent = `score ${scoreVal}`;
  sp.className = 'pill ' + ((scorecard.resilienceScore || 100) >= 80 ? 'pill-ok' : ((scorecard.resilienceScore || 0) >= 50 ? 'pill-warn' : 'pill-err'));
  document.getElementById('scorecard').textContent = JSON.stringify(scorecard, null, 2);
  document.getElementById('bedrock-fis').textContent = JSON.stringify({
    bedrockRules: bedrock.rules || bedrock,
    fisExperiments: fis.experiments || [],
  }, null, 2);
  renderXRayGraph(xrayGraph);
  document.getElementById('mesh-stats').textContent = JSON.stringify({
    route53: adminStats.route53 || {},
    xray: adminStats.xray || {},
    cognitoIdentity: adminStats.cognitoIdentity || {},
    bedrockAgent: adminStats.bedrockAgent || {},
    firehose: adminStats.firehose || [],
    pipes: adminStats.pipes || [],
    appconfig: adminStats.appconfig || {},
  }, null, 2);
  document.getElementById('wa-report').textContent = JSON.stringify({
    findings: wa.findings || [], iamSummary: wa.iamSummary || {}, leastPrivilegePolicy: iam.leastPrivilegePolicy || {},
  }, null, 2);
  document.getElementById('traces').textContent = JSON.stringify({
    namespaces: ns.namespaces || [], bufferedSpans: traces.buffered || 0, recentSpans: traces.spans || [],
  }, null, 2);

  const tbody = document.getElementById('ops-body');
  tbody.innerHTML = (metrics.operations || []).map(o =>
    `<tr><td>${o.service}</td><td>${o.operation}</td><td class="num">${o.total}</td><td class="num">${o.p50Us}</td><td class="num">${o.p99Us}</td><td class="num">${o.throttled}</td></tr>`
  ).join('');
  await refreshBrowse();
}
refreshAll();
setInterval(refreshAll, 2000);
</script>
</body>
</html>
"##;
