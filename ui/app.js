const $ = (selector, root = document) => root.querySelector(selector);
const content = $("#content");
const approvalMode = new URLSearchParams(location.search).has("approval");
if (approvalMode) document.body.classList.add("approval-mode");
const state = {
  page: "tower",
  status: {},
  snapshot: {},
  flights: [],
  tasks: [],
  approvals: [],
  history: [],
  token: sessionStorage.getItem("eg-token") || "",
  stream: null,
};
const fragment = new URLSearchParams(location.hash.slice(1));
if (fragment.has("token")) {
  state.token = fragment.get("token");
  sessionStorage.setItem("eg-token", state.token);
  history.replaceState(null, "", location.pathname + location.search);
}
const escape = (value) =>
  String(value ?? "").replace(
    /[&<>"']/g,
    (char) =>
      ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[
        char
      ],
  );
const money = (value) => "$" + ((value || 0) / 1000000).toFixed(4);
const short = (value) => String(value || "").slice(0, 10);
function toast(text, error = false) {
  const node = $("#toast");
  node.textContent = text;
  node.classList.remove("hidden");
  node.classList.toggle("error", error);
  clearTimeout(toast.timer);
  toast.timer = setTimeout(() => node.classList.add("hidden"), 6500);
}
async function api(path, options = {}) {
  const response = await fetch("/api" + path, {
    ...options,
    headers: {
      Authorization: "Bearer " + state.token,
      "Content-Type": "application/json",
      ...options.headers,
    },
  });
  if (response.status === 401) {
    $("#login-error").textContent = "The admin token is missing or invalid.";
    if (!$("#login").open) $("#login").showModal();
    throw new Error("Admin token required");
  }
  if (!response.ok) {
    const result = await response.json().catch(() => ({}));
    throw new Error(result.error || `Gateway returned ${response.status}`);
  }
  return response.json();
}
function modal(html) {
  $("#modal-content").innerHTML = html;
  if (!$("#modal").open) $("#modal").showModal();
}
$("#close-modal").onclick = () => $("#modal").close();
$("#login-form").onsubmit = async (event) => {
  event.preventDefault();
  state.token = $("#admin-token").value.trim();
  try {
    await refresh();
    sessionStorage.setItem("eg-token", state.token);
    $("#login").close();
    subscribe();
  } catch (error) {
    $("#login-error").textContent = error.message;
  }
};
$("#lock").onclick = async () => {
  if (state.sso) {
    const response = await fetch("/auth/logout", { method: "POST" });
    if (!response.ok) {
      toast("Could not sign out", true);
      return;
    }
    state.sso = null;
  }
  state.token = "";
  sessionStorage.removeItem("eg-token");
  state.stream?.abort();
  $("#login").showModal();
};
document
  .querySelectorAll("nav button")
  .forEach((button) => (button.onclick = () => navigate(button.dataset.page)));
function navigate(page) {
  clearInterval(navigate.canaryTimer);
  state.page = page;
  document
    .querySelectorAll("nav button")
    .forEach((button) =>
      button.classList.toggle("selected", button.dataset.page === page),
    );
  render();
  if (page === "twin") {
    // A different replica may have served the request that ended the trial.
    navigate.canaryTimer = setInterval(refreshCanary, 3000);
  }
}
async function refresh() {
  const draft = $("#snapshot-editor");
  if (draft && draft.value !== JSON.stringify(state.snapshot, null, 2))
    state.policyDraft = draft.value;
  const [status, snapshot, flights, tasks, approvals, versions] =
    await Promise.all(
      [
        "/status",
        "/snapshot",
        "/flights",
        "/tasks",
        "/approvals",
        "/snapshots",
      ].map((path) => api(path)),
    );
  Object.assign(state, {
    status,
    snapshot: snapshot.snapshot,
    flights,
    tasks,
    approvals,
    history: versions,
  });
  $("#revision").textContent = "rev " + short(status.revision);
  $("#status-dot").classList.add("ready");
  $("#connection-status").textContent = "Gateway connected";
  $("#mode-label").textContent =
    status.mode === "enterprise" ? "Enterprise gateway" : "Local gateway";
  const count = approvals.filter(
    (approval) => approval.state === "pending",
  ).length;
  $("#approval-count").textContent = count;
  $("#approval-button").classList.toggle("hidden", count === 0);
  render();
  if (approvalMode) showApprovals();
  else if (status.onboarding && !state.onboardingShown) {
    state.onboardingShown = true;
    await discoverApps();
  }
}
async function subscribe() {
  state.stream?.abort();
  const controller = new AbortController();
  state.stream = controller;
  try {
    const response = await fetch("/api/events", {
      headers: { Authorization: "Bearer " + state.token },
      signal: controller.signal,
    });
    if (!response.ok) throw new Error("Event stream unavailable");
    const reader = response.body.getReader();
    const decoder = new TextDecoder();
    let pending = "";
    while (!controller.signal.aborted) {
      const { value, done } = await reader.read();
      if (done) break;
      pending += decoder.decode(value, { stream: true });
      let end;
      while ((end = pending.indexOf("\n\n")) >= 0) {
        const block = pending.slice(0, end);
        pending = pending.slice(end + 2);
        const line = block.split("\n").find((line) => line.startsWith("data:"));
        if (!line) continue;
        const event = JSON.parse(line.slice(5));
        if (event.kind === "config_error") toast(event.error, true);
        else {
          clearTimeout(subscribe.refreshTimer);
          subscribe.refreshTimer = setTimeout(
            () => refresh().catch((error) => toast(error.message, true)),
            250,
          );
        }
      }
    }
  } catch (error) {
    if (error.name === "AbortError") return;
  }
  $("#connection-status").textContent = "Reconnecting";
  $("#status-dot").classList.remove("ready");
  if (!controller.signal.aborted && (state.token || state.sso))
    setTimeout(subscribe, 3000);
}
const titles = {
  tower: ["OVERVIEW", "Control tower"],
  connections: ["CONNECTIONS", "Your connected world"],
  policies: ["POLICIES", "Shape your gateway"],
  flights: ["OBSERVABILITY", "Every decision, explained"],
  tasks: ["ACCESS & SPEND", "Tasks & budgets"],
  twin: ["CHANGE MANAGEMENT", "Try it before it flies"],
};
function render() {
  $("#breadcrumb").textContent = titles[state.page][0];
  $("#page-title").textContent = titles[state.page][1];
  ({
    tower: renderTower,
    connections: renderConnections,
    policies: renderPolicies,
    flights: renderFlights,
    tasks: renderTasks,
    twin: renderTwin,
  })[state.page]();
  content
    .querySelectorAll("[data-trace]")
    .forEach((row) => (row.onclick = () => explain(row.dataset.trace)));
}
function stats() {
  const tokens = state.flights.reduce(
    (sum, flight) => sum + flight.input_tokens + flight.output_tokens,
    0,
  );
  return `<div class="stats"><div class="stat"><span class="stat-label">Requests observed</span><strong>${state.status.requests || 0}</strong><small>Latest 1,000 requests</small></div><div class="stat"><span class="stat-label">Recorded spend</span><strong>${money(state.status.cost_microusd)}</strong><small>Provider usage or retained reservation</small></div><div class="stat"><span class="stat-label">Tokens reported</span><strong>${tokens.toLocaleString()}</strong><small>Latest ${state.flights.length} records</small></div><div class="stat"><span class="stat-label">Active tasks</span><strong>${state.tasks.filter((task) => !task.revoked && task.expires_at > Date.now()).length}</strong><small>${state.status.errors || 0} errors in recent traffic</small></div></div>`;
}
function flightTable(flights) {
  if (!flights.length)
    return '<div class="empty">Your first request will appear here.<br>Connect a model or service to start recording decisions.</div>';
  return `<table><thead><tr><th>TIME</th><th>REQUEST</th><th>TARGET</th><th>STATUS</th><th>LATENCY</th><th>COST</th></tr></thead><tbody>${flights.map((flight) => `<tr data-trace="${escape(flight.id)}"><td>${new Date(flight.timestamp).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", second: "2-digit" })}</td><td title="${escape(flight.path)}">${escape(flight.method)} ${escape(flight.path)}</td><td>${escape(flight.target || "—")}</td><td><span class="pill ${flight.status >= 400 || flight.error ? "error" : ""}">${flight.status}</span></td><td>${flight.latency_ms} ms</td><td>${money(flight.cost_microusd)}</td></tr>`).join("")}</tbody></table>`;
}
function renderTower() {
  const targets = Object.entries(state.snapshot.targets || {});
  const tasks = state.tasks.filter((task) => !task.revoked).slice(0, 3);
  content.innerHTML =
    stats() +
    `<section class="panel"><div class="panel-head"><h3>Traffic, in plain sight</h3><small>${targets.length} destinations · ${(state.snapshot.routes || []).length} routes</small></div><div class="topology"><canvas aria-hidden="true"></canvas><div class="graph-column"><span class="graph-label">YOUR APPS</span>${tasks.length ? tasks.map((task) => `<div class="graph-node">${escape(task.spec.name)}<small>${escape(task.spec.identity)}</small></div>`).join("") : '<div class="graph-node">Your applications<small>Waiting to connect</small></div>'}</div><div class="graph-column"><span class="graph-label">YOUR RULES</span><button class="graph-node gateway" id="graph-gateway">easegress<small>${Object.keys(state.snapshot.policies || {}).length} policies · ${short(state.status.revision)}</small></button></div><div class="graph-column"><span class="graph-label">YOUR DESTINATIONS</span>${
      targets.length
        ? targets
            .slice(0, 4)
            .map(
              ([name, target]) =>
                `<div class="graph-node">${escape(name)}<small>${escape(target.kind)} · ${escape(target.protocol || "http")}</small></div>`,
            )
            .join("")
        : '<button class="graph-node" id="graph-connect">+ Add a connection<small>Models, tools or services</small></button>'
    }</div></div></section><div class="split"><section class="panel"><div class="panel-head"><h3>Request activity</h3><small>Last 30 minutes</small></div><div class="activity-chart" id="activity"></div><div class="activity-legend"><span>30 min ago</span><span>now</span></div></section><section class="panel"><div class="panel-head"><h3>Workspace health</h3><span class="pill">Ready</span></div><div class="list-item"><span class="success">◉</span><div class="grow">Snapshot compiled<small>Configuration is validated before activation</small></div></div><div class="list-item"><span class="success">◉</span><div class="grow">${state.status.capture_bodies ? "Replay capture enabled" : "Metadata recording enabled"}<small>${state.status.capture_bodies ? "Policy-redacted JSON bodies retained locally" : "Enable body capture explicitly for content replay"}</small></div></div><div class="list-item"><span class="success">◉</span><div class="grow">${state.status.mode === "enterprise" ? "Explicit promotion approval" : "Personal workspace"}<small>Last-known configuration persists across restarts</small></div></div></section></div><section class="panel"><div class="panel-head"><h3>Recent flights</h3><button id="all-flights">View black box ↗</button></div>${flightTable(state.flights.slice(0, 5))}</section>`;
  $("#graph-gateway").onclick = () => navigate("policies");
  const connect = $("#graph-connect");
  if (connect) connect.onclick = connectDialog;
  $("#all-flights").onclick = () => navigate("flights");
  const bins = Array(30).fill(0);
  for (const flight of state.flights) {
    const minute = Math.floor((Date.now() - flight.timestamp) / 60000);
    if (minute >= 0 && minute < 30) bins[29 - minute]++;
  }
  const max = Math.max(1, ...bins);
  $("#activity").innerHTML = bins
    .map(
      (count) =>
        `<div class="bar" title="${count} requests" style="height:${Math.max(1, (count / max) * 100)}%"></div>`,
    )
    .join("");
  requestAnimationFrame(drawGraph);
}
function drawGraph() {
  const topology = $(".topology");
  if (!topology) return;
  const canvas = $("canvas", topology);
  const rect = topology.getBoundingClientRect();
  const ratio = devicePixelRatio || 1;
  canvas.width = rect.width * ratio;
  canvas.height = rect.height * ratio;
  const context = canvas.getContext("2d");
  context.scale(ratio, ratio);
  context.strokeStyle = "#526647";
  context.lineWidth = 1;
  const columns = topology.querySelectorAll(".graph-column");
  const gateway = $(".gateway", topology).getBoundingClientRect();
  for (const index of [0, 2])
    columns[index].querySelectorAll(".graph-node").forEach((node) => {
      const box = node.getBoundingClientRect();
      const from =
        index === 0
          ? [box.right - rect.left, box.top + box.height / 2 - rect.top]
          : [
              gateway.right - rect.left,
              gateway.top + gateway.height / 2 - rect.top,
            ];
      const to =
        index === 0
          ? [
              gateway.left - rect.left,
              gateway.top + gateway.height / 2 - rect.top,
            ]
          : [box.left - rect.left, box.top + box.height / 2 - rect.top];
      const middle = (from[0] + to[0]) / 2;
      context.beginPath();
      context.moveTo(...from);
      context.bezierCurveTo(middle, from[1], middle, to[1], ...to);
      context.stroke();
    });
}
function renderConnections() {
  const targets = Object.entries(state.snapshot.targets || {});
  content.innerHTML = `<div class="panel-head"><h3>${targets.length} connected destinations</h3><div class="connection-actions"><button id="discover">Discover local apps</button><button id="system-proxy">System integration</button><button id="https-sharing">HTTPS shares</button><button id="recipes">Recipes</button></div></div><div class="cards">${targets.map(([name, target]) => `<article class="card"><div class="icon">${target.kind === "model" ? "✧" : target.kind === "tool" ? "⌘" : "⇄"}</div><h2>${escape(name)}</h2><p>${escape(target.url)}</p><span class="pill">${escape(target.kind)}</span> <span class="pill">${escape(target.protocol)}</span><p>${target.credential ? "Credential reference · " + escape(target.credential) : "No upstream credential configured"}</p><div class="card-actions"><button data-edit="${escape(name)}">Edit configuration</button></div></article>`).join("") || '<div class="empty">Connect your first model, MCP server or HTTP service.</div>'}</div>`;
  $("#discover").onclick = discoverApps;
  $("#system-proxy").onclick = () =>
    showSystemProxy().catch((error) => toast(error.message, true));
  $("#https-sharing").onclick = () =>
    showSharing().catch((error) => toast(error.message, true));
  $("#recipes").onclick = () =>
    showRecipes().catch((error) => toast(error.message, true));
  content
    .querySelectorAll("[data-edit]")
    .forEach((button) => (button.onclick = () => navigate("policies")));
}
function renderPolicies() {
  content.innerHTML = `<section class="panel"><div class="panel-head"><div><h3>Active snapshot</h3><p class="muted">Routes, targets, CEL policies and flow graphs share one version.</p></div><span class="pill">rev ${short(state.status.revision)}</span></div><label class="sr-only" for="snapshot-editor">Configuration snapshot</label><textarea id="snapshot-editor" class="code snapshot-editor" spellcheck="false">${escape(state.policyDraft || JSON.stringify(state.snapshot, null, 2))}</textarea><div class="snapshot-toolbar"><button id="redact-recipe">+ Privacy policy</button><button id="approval-recipe">+ Tool approval</button><button class="primary" id="test-snapshot">Compile & run twin →</button></div></section>`;
  $("#test-snapshot").onclick = async () => {
    try {
      const snapshot = JSON.parse($("#snapshot-editor").value);
      await testSnapshot(snapshot);
    } catch (error) {
      toast(error.message, true);
    }
  };
  $("#redact-recipe").onclick = () => {
    const snapshot = JSON.parse($("#snapshot-editor").value);
    snapshot.policies ||= {};
    snapshot.policies.privacy = {
      redact: [
        "[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\\.[A-Za-z]{2,}",
        "sk-[A-Za-z0-9_-]{16,}",
      ],
    };
    snapshot.routes.forEach((route) => {
      route.policies ||= [];
      if (!route.policies.includes("privacy")) route.policies.push("privacy");
    });
    $("#snapshot-editor").value = JSON.stringify(snapshot, null, 2);
    toast("Privacy policy added to the draft. Run the twin to publish.");
  };
  $("#approval-recipe").onclick = () => {
    modal(
      '<h2>Require human approval</h2><form id="approval-policy"><label>Namespaced MCP tool<input name="tool" placeholder="mail__send" required></label><button class="primary">Add to draft</button></form>',
    );
    $("#approval-policy").onsubmit = (event) => {
      event.preventDefault();
      const tool = new FormData(event.target).get("tool");
      const snapshot = JSON.parse($("#snapshot-editor").value);
      snapshot.policies ||= {};
      snapshot.policies.tool_approval = { approval_tools: [tool] };
      $("#snapshot-editor").value = JSON.stringify(snapshot, null, 2);
      $("#modal").close();
    };
  };
}
function saveToolDialog(calls) {
  const tasks = new Map();
  for (const call of calls) {
    if (!tasks.has(call.task_id)) tasks.set(call.task_id, []);
    tasks.get(call.task_id).push(call);
  }
  modal(`<h2>Save as Tool</h2>
    <form id="save-tool-form">
      <label>Source task<select name="task">${[...tasks].map(([id, records]) =>
        `<option value="${escape(id)}">${escape(records[0].identity)} · ${escape(state.tasks.find((t) => t.id === id)?.spec.name)} · ${short(id)}</option>`
      ).join("")}</select></label>
      <h3>Read-only calls</h3>
      <p class="muted">Choose up to 16 calls in execution order. Twin checks the bindings offline.</p>
      <div id="source-calls"></div>
      <div class="form-row">
        <label>Tool name<input name="tool" maxlength="48" pattern="[A-Za-z0-9_\\-]+" required></label>
        <label>Version<input name="version" value="1.0.0" required></label>
      </div>
      <label>When should an agent use this tool?<textarea name="description" maxlength="512" required></textarea></label>
      <p class="error" role="alert"></p>
      <button class="primary" type="submit">Generate Recipe & run Twin</button>
    </form>`);
  const form = $("#save-tool-form");
  const selectCalls = () => {
    const records = tasks.get(form.elements.task.value);
    $("#source-calls").innerHTML = [...records].sort((a, b) => a.timestamp - b.timestamp)
      .map((call) => `<label class="toggle">
        <input type="checkbox" name="trace" value="${escape(call.id)}" ${records.length <= 16 ? "checked" : ""}>
        ${escape(call.tool_call.tool)} · ${new Date(call.timestamp).toLocaleTimeString()} · ${short(call.id)}
      </label>`).join("");
  };
  form.elements.task.onchange = selectCalls;
  selectCalls();
  form.onsubmit = async (event) => {
    event.preventDefault();
    const fields = new FormData(form);
    const button = $("button", form);
    button.disabled = true;
    try {
      const report = await api("/recipes/from-flights", {
        method: "POST",
        body: JSON.stringify({
          name: fields.get("tool").trim(), description: fields.get("description").trim(),
          version: fields.get("version").trim(), trace_ids: fields.getAll("trace"),
        }),
      });
      showReport(report);
    } catch (error) {
      $(".error", form).textContent = error.message;
      button.disabled = false;
    }
  };
}

function renderFlights() {
  content.innerHTML = `<section class="panel"><div class="panel-head"><h3>Request & decision history</h3>${state.status.mode === "personal" ? `<button id="capture-replay">${state.status.capture_bodies ? "Pause replay capture" : "Enable replay capture"}</button>` : ""}</div>${flightTable(state.flights)}</section>`;
  const calls = state.flights.filter((flight) => flight.tool_call && flight.revision === state.status.revision);
  if (!state.sso || state.sso.operator) {
    const header = $(".panel-head", content);
    header.insertAdjacentHTML("beforeend", '<button id="save-tool" class="primary">Save as Tool</button>');
    $("#save-tool").onclick = () => {
      if (calls.length) return saveToolDialog(calls);
      modal(`<h2>Save as Tool</h2><p>Add the names of read-only MCP tools to <code>recipe_sources</code> in Policies &amp; flows, publish the snapshot, then call the tools with one task token.</p>
        <pre>"recipe_sources": ["k8s__pod_status", "k8s__pod_events"]</pre>
        <p class="muted">Only successful calls from the current revision can be saved.</p>`);
    };
  }
  const recording = $("#capture-replay");
  if (recording)
    recording.onclick = () => {
      const enabled = !state.status.capture_bodies;
      modal(
        `<h2>${enabled ? "Enable request replay?" : "Pause request replay?"}</h2><p class="muted">${enabled ? "The gateway will keep policy-transformed request bodies in its local database so you can replay route decisions." : "Future requests will retain their decision metadata."}</p><button class="primary" id="confirm-recording">${enabled ? "Enable capture" : "Pause capture"}</button>`,
      );
      $("#confirm-recording").onclick = async () => {
        try {
          await api("/settings/recording", {
            method: "POST",
            body: JSON.stringify({ enabled }),
          });
          $("#modal").close();
          await refresh();
        } catch (error) {
          toast(error.message, true);
        }
      };
    };
}
async function explain(id) {
  try {
    const flight = await api("/flights/" + id);
    modal(
      `<span class="eyebrow">FLIGHT RECORD</span><h2>${escape(flight.method)} ${escape(flight.path)}</h2><p class="muted">${escape(flight.id)}</p>${flight.decisions.map((decision) => `<div class="list-item"><span class="pill">${escape(decision.verdict)}</span><div class="grow">${escape(decision.stage)}<small>${escape(decision.reason)}</small></div></div>`).join("")}<pre>${escape(JSON.stringify(flight, null, 2))}</pre>${flight.replay ? '<button id="replay-flight">Replay policy decisions</button>' : '<p class="muted">Request body was not captured.</p>'}`,
    );
    if (flight.replay)
      $("#replay-flight").onclick = async () => {
        try {
          showReport(
            await api("/flights/" + id + "/replay", {
              method: "POST",
              body: "{}",
            }),
          );
        } catch (error) {
          toast(error.message, true);
        }
      };
  } catch (error) {
    toast(error.message, true);
  }
}
function renderTasks() {
  content.innerHTML = `<section class="panel"><div class="panel-head"><h3>Delegated access</h3><button id="new-task" class="primary">+ Issue task token</button></div>${state.tasks.length ? state.tasks.map((task) => `<div class="list-item"><div class="grow">${escape(task.spec.name)} <span class="pill ${task.revoked ? "error" : ""}">${task.revoked ? "Revoked" : task.expires_at < Date.now() ? "Expired" : "Active"}</span><small>${escape(task.spec.identity)} · expires ${new Date(task.expires_at).toLocaleString()} · ${task.requests} requests</small></div><div>${money(task.spent_microusd)}<small>${task.spec.budget_microusd == null ? "No budget cap" : "of " + money(task.spec.budget_microusd)} · ${money(task.reserved_microusd)} reserved</small></div>${task.revoked ? "" : `<button class="danger" data-revoke="${escape(task.id)}">Revoke</button>`}</div>`).join("") : '<div class="empty">Issue a scoped virtual token to connect your first app.<br>Upstream credentials stay in your gateway.</div>'}</section>`;
  $("#new-task").onclick = () => {
    modal(
      '<h2>Give an app its own identity</h2><form id="task-form"><div class="form-row"><label>Task name<input name="name" required placeholder="My coding assistant"></label><label>Identity<input name="identity" required placeholder="alice"></label></div><div class="form-row"><label>Expires in hours<input name="hours" type="number" value="24" min="0.001" max="720" step="any" required></label><label>Budget in USD<input name="budget" type="number" min="0" step="0.01" placeholder="Optional"></label></div><label>Allowed route names<input name="routes" placeholder="Comma-separated, empty for all routes"></label><label>Allowed tool names<input name="tools" placeholder="mail__send, calendar__read"></label><button class="primary">Issue token</button></form>',
    );
    $("#task-form").onsubmit = async (event) => {
      event.preventDefault();
      const data = Object.fromEntries(new FormData(event.target));
      try {
        const result = await api("/tasks", {
          method: "POST",
          body: JSON.stringify({
            name: data.name,
            identity: data.identity,
            expires_in_seconds: Math.round(Number(data.hours) * 3600),
            budget_microusd: data.budget
              ? Math.round(Number(data.budget) * 1000000)
              : null,
            routes: data.routes
              .split(",")
              .map((v) => v.trim())
              .filter(Boolean),
            tools: data.tools
              .split(",")
              .map((v) => v.trim())
              .filter(Boolean),
          }),
        });
        modal(
          `<h2>Your task token</h2><p class="muted">Copy it now. Only its hash is stored.</p><pre>${escape(result.token)}</pre><p class="muted">Use it as a Bearer token, or set <code>EASEGRESS_TASK_TOKEN</code> before running <code>eg connect</code>.</p>`,
        );
        await refresh();
      } catch (error) {
        toast(error.message, true);
      }
    };
  };
  content.querySelectorAll("[data-revoke]").forEach(
    (button) =>
      (button.onclick = async () => {
        try {
          await api("/tasks/" + button.dataset.revoke, { method: "DELETE" });
          await refresh();
          toast("Task credential revoked");
        } catch (error) {
          toast(error.message, true);
        }
      }),
  );
}
function canaryDialog() {
  const routes = state.snapshot.routes.filter(
    (route) => !route.gateway && state.snapshot.targets[route.target]?.kind === "model",
  );
  const models = Object.entries(state.snapshot.targets).filter(([, target]) => target.kind === "model");
  if (!routes.length) {
    toast("Connect a model with a direct route first.", true);
    return;
  }
  modal(`
    <h2>Try a model with selected tasks</h2>
    <form id="canary-form">
      <label>Route<select name="route">${routes.map((r) =>
        `<option value="${escape(r.name)}">${escape(r.name)} · ${escape(r.prefix)}</option>`).join("")}</select></label>
      <div class="form-row">
        <label>Destination<select name="target">${models.map(([name]) =>
          `<option value="${escape(name)}">${escape(name)}</option>`).join("")}</select></label>
        <label>Candidate model ID<input name="model" required></label>
      </div>
      <div class="form-row">
        <label>Input USD / million tokens<input name="input" type="number" min="0" step="0.001" required></label>
        <label>Output USD / million tokens<input name="output" type="number" min="0" step="0.001" required></label>
      </div>
      <div class="form-row">
        <label>Roll back after this many failures<input name="threshold" type="number" min="1" max="100" required value="1"></label>
        <label>Duration in minutes<input name="minutes" type="number" min="1" max="1440" required value="30"></label>
      </div>
      <p class="muted">HTTP 429, upstream 5xx and transport failures count toward rollback. Other tasks keep the current model.</p>
      <h3>Tasks</h3><div id="canary-tasks"></div>
      <button class="primary" type="submit">Run Twin checks →</button>
    </form>`);
  const form = $("#canary-form");
  const fields = form.elements;
  const selectTarget = () => {
    const target = state.snapshot.targets[fields.target.value];
    fields.model.value = target.model || "";
    for (const rate of ["input", "output"]) {
      fields[rate].value = (target[rate + "_microusd_per_token"] || 0)
        + (target[rate + "_nanousd_per_token"] || 0) / 1000;
    }
  };
  const selectRoute = () => {
    const route = routes.find((r) => r.name === fields.route.value);
    fields.target.value = route.target;
    selectTarget();
    const tasks = state.tasks.filter((task) =>
      !task.revoked && task.expires_at > Date.now() &&
      (!task.spec.routes.length || task.spec.routes.includes(route.name)));
    $("#canary-tasks").innerHTML = tasks.map((task) =>
      `<label class="toggle"><input type="checkbox" name="task" value="${escape(task.id)}">${escape(task.spec.name)} · ${escape(task.spec.identity)} · ${short(task.id)}</label>`
    ).join("") || '<p class="muted">Issue a task token with access to this route first.</p>';
    $("button", form).disabled = !tasks.length;
  };
  fields.route.onchange = selectRoute;
  fields.target.onchange = selectTarget;
  selectRoute();
  form.onsubmit = async (event) => {
    event.preventDefault();
    const data = new FormData(form);
    const ids = data.getAll("task");
    if (!ids.length) return toast("Select at least one task.", true);
    const snapshot = structuredClone(state.snapshot);
    const route = snapshot.routes.find((r) => r.name === data.get("route"));
    const previous = snapshot.targets[route.target];
    const model = data.get("model").trim();
    if (!model || (route.target === data.get("target") && previous.model === model))
      return toast("Enter a different model ID or select a new destination.", true);
    const from = previous.model || route.target;
    route.target = data.get("target");
    const target = snapshot.targets[route.target];
    target.model = model;
    for (const rate of ["input", "output"]) {
      const nanos = Math.round(Number(data.get(rate)) * 1000);
      target[rate + "_microusd_per_token"] = Math.floor(nanos / 1000);
      target[rate + "_nanousd_per_token"] = nanos % 1000;
    }
    const cases = state.tasks.filter((task) => ids.includes(task.id)).map((task) => ({
      name: task.spec.name, identity: task.spec.identity, path: route.prefix,
      method: route.methods.includes("POST") || route.methods.includes("*") ? "POST" : route.methods[0],
      host: route.hostnames?.[0]?.replace(/^\*\./, "trial."),
      body: { model, messages: [{ role: "user", content: "Canary check" }] },
      expect: "allow", expect_target: route.target,
    }));
    try {
      const report = await api("/twin", { method: "POST", body: JSON.stringify({snapshot, cases}) });
      const trial = { report_id: report.id, route: route.name, task_ids: ids,
        failure_threshold: Number(data.get("threshold")), duration_seconds: Number(data.get("minutes")) * 60 };
      modal(`<h2>${escape(from)} → ${escape(model)}</h2>
        <p>Route ${escape(route.name)} · ${ids.length} selected ${ids.length === 1 ? "task" : "tasks"} · ${trial.duration_seconds / 60} min</p>
        <p class="muted">${escape(route.target)} · $${escape(data.get("input"))} input and $${escape(data.get("output"))} output per million tokens.
        Restore ${escape(from)} after ${trial.failure_threshold} upstream ${trial.failure_threshold === 1 ? "failure" : "failures"}.</p>
        ${report.cases.map((test) => `<div class="report-case ${test.passed ? "" : "failed"}">${test.passed ? "✓" : "×"} ${escape(test.name || test.path)} ${escape(test.after.reason)}</div>`).join("")}
        <div class="form-actions"><button id="approve-canary" class="primary" ${report.passed ? "" : "disabled"}>Approve live canary</button></div>`);
      $("#approve-canary").onclick = async () => {
        try {
          await api("/twin/canary", {method: "POST", body: JSON.stringify({...trial, approved: true})});
          $("#modal").close();
          await refreshCanary();
        } catch (error) {
          toast(error.message, true);
        }
      };
    } catch (error) {
      toast(error.message, true);
    }
  };
}

async function refreshCanary() {
  const panel = $("#canary-panel");
  if (!panel || $("#login").open) return;
  try {
    const trial = await api("/twin/canary");
    if (!panel.isConnected) return;
    const live = trial?.active;
    const tasks = trial?.task_ids.map((id) =>
      escape(state.tasks.find((task) => task.id === id)?.spec.name || short(id)));
    panel.innerHTML = `<div class="panel-head"><h3>Model canary</h3>
      <button id="canary-action" class="${live ? "" : "primary"}" ${state.sso && !state.sso.operator ? "hidden" : ""}>${live ? "Stop canary" : "Try a model"}</button></div>
      ${trial ? `<div class="list-item">
        <span class="pill">${live ? "Live" : "Ended"}</span>
        <div class="grow">${escape(trial.previous_model)} → ${escape(trial.model || trial.target)}
        <small>${escape(trial.route)} · ${tasks.join(", ")} · ${live
          ? "Expires " + new Date(trial.expires_at).toLocaleString() : escape(trial.reason)}</small></div></div>
        <div class="list-item">
          <div class="grow">${trial.completed}<small>Completed</small></div>
          <div class="grow">${trial.failures} / ${trial.failure_threshold}<small>Failures / limit</small></div>
          <div class="grow">${trial.mean_first_token_ms == null ? "—" : trial.mean_first_token_ms + " ms"}<small>Mean first token</small></div>
          <div class="grow">$${(trial.cost_microusd / 1000000).toFixed(6)}<small>Canary spend</small></div>
        </div>` : '<p class="empty">Test a model on selected tasks with automatic rollback.</p>'}`;
    $("#canary-action", panel).onclick = async () => {
      if (!live) return canaryDialog();
      try {
        await api("/twin/canary/" + trial.id + "/stop", {method: "POST"});
        await refreshCanary();
      } catch (error) {
        toast(error.message, true);
      }
    };
  } catch (error) {
    panel.textContent = error.message;
  }
}

function renderTwin() {
  content.innerHTML = `<section class="panel"><div class="panel-head"><div><h3>Configuration history</h3><p class="muted">Restore a previous snapshot. Usage and task revocations remain durable.</p></div><button id="edit-candidate">Create a candidate →</button></div>${state.history.map((version) => `<div class="list-item"><span class="pill">${short(version.revision)}</span><div class="grow">${escape(version.snapshot.description || "Configuration snapshot")}<small>${new Date(version.created).toLocaleString()}</small></div>${version.revision === state.status.revision ? '<span class="success">Active</span>' : `<button data-rollback="${version.revision}">Restore</button>`}</div>`).join("")}</section><section class="panel"><div class="panel-head"><h3>What a twin report verifies</h3></div><div class="empty">The twin compiles an isolated snapshot and compares routing, CEL decisions and request transforms.<br>It never sends replay traffic to live upstreams. Model quality, external effects and streaming timing need live verification.</div></section>`;
  content.insertAdjacentHTML("afterbegin", '<section class="panel" id="canary-panel"></section>');
  refreshCanary();
  $("#edit-candidate").onclick = () => navigate("policies");
  content.querySelectorAll("[data-rollback]").forEach(
    (button) =>
      (button.onclick = () => {
        const revision = button.dataset.rollback;
        modal(
          `<h2>Restore revision ${short(revision)}?</h2><p class="muted">New requests will use this configuration. In-flight requests retain their original snapshot.</p><button id="confirm-rollback" class="primary">Restore this revision</button>`,
        );
        $("#confirm-rollback").onclick = async () => {
          try {
            await api("/snapshots/" + revision + "/rollback", {
              method: "POST",
              body: JSON.stringify({
                expected_revision: state.status.revision,
                approved: true,
              }),
            });
            $("#modal").close();
            await refresh();
            toast("Configuration restored");
          } catch (error) {
            toast(error.message, true);
          }
        };
      }),
  );
}
async function testSnapshot(snapshot) {
  const cases = (snapshot.routes || []).map((route) => ({
    name: route.name + " smoke",
    method: route.methods?.find((method) => method !== "*") || "GET",
    path: route.prefix,
    identity: "local",
    body: {},
    expect: "allow",
  }));
  const report = await api("/twin", {
    method: "POST",
    body: JSON.stringify({ snapshot, cases }),
  });
  showReport(report);
}
function showReport(report) {
  modal(
    `<span class="eyebrow">OFFLINE POLICY REPLAY</span><h2 class="${report.passed ? "success" : "error"}">${report.passed ? "Candidate compiled · checks passed" : `${report.failures} checks need attention`}</h2><p class="muted">${short(report.base_revision)} → ${short(report.candidate_revision)}</p>${report.cases.map((test) => `<div class="report-case ${test.passed ? "" : "failed"}">${test.passed ? "✓" : "×"} ${escape(test.name || test.method + " " + test.path)}<small> ${test.after.allowed ? "allowed" : "denied"}${test.changed ? " · decision changed" : ""}</small>${test.after.reason ? "<p>" + escape(test.after.reason) + "</p>" : ""}</div>`).join("")}<p class="muted">${escape(report.limitations.join(" "))}</p><details><summary>Configuration diff & details</summary><pre>${escape(JSON.stringify(report, null, 2))}</pre></details><div class="form-actions"><button id="discard-report">Keep current configuration</button><button id="promote-report" class="primary" ${report.passed && report.cases.length ? "" : "disabled"}>Publish this revision →</button></div>`,
  );
  const tool = report.mode === "offline_tool_replay" && report.tool;
  if (tool) {
    const recipe = report.snapshot.tool_recipes[tool];
    $("#modal-content .eyebrow").textContent = "TWIN · OFFLINE TOOL REPLAY";
    $("#modal-content h2").textContent = report.passed ? "Review " + tool : "Review failed checks";
    $("#modal-content h2").insertAdjacentHTML("afterend", `
      <p>${escape(recipe.description)}</p>
      <p><code>POST /tools/${escape(tool)}</code> · <code>saved__${escape(tool)}</code></p>
      <p>Inputs · ${Object.entries(recipe.inputs).map(([key, type]) =>
        `${escape(key)} (${escape(type)})`).join(", ") || "None"}</p>
      ${recipe.steps.map((step, index) => `<div class="list-item">
        <span class="pill">${index + 1}</span><div class="grow">${escape(step.tool)}
        <small>${Object.entries(step.arguments).map(([key, source]) =>
          `${escape(key)} ← ${source.input ? "input." + escape(source.input) :
            "step " + (source.step + 1) + "." + escape(source.field)}`).join(" · ")}</small>
        <small>Returns ${escape(Object.keys(step.outputs).join(", "))}</small></div></div>`).join("")}
      <p class="muted">Granting this tool permits these reads with new input values. Each call uses live upstream data and counts toward the task allowance.</p>`);
    $("#promote-report").textContent = "Approve & publish tool";
  }
  $("#discard-report").onclick = () => $("#modal").close();
  $("#promote-report").onclick = async () => {
    try {
      await api("/promote", {
        method: "POST",
        body: JSON.stringify({ report_id: report.id, approved: true }),
      });
      $("#modal").close();
      if (!tool) state.policyDraft = null;
      await refresh();
      toast(tool ? "Published saved__" + tool + " and POST /tools/" + tool : "Snapshot published");
    } catch (error) {
      toast(error.message, true);
    }
  };
}
function connectDialog() {
  modal(
    '<span class="eyebrow">ADD A DESTINATION</span><h2>Bring your world together.</h2><form id="connect-form"><div class="form-row"><label>Name<input name="name" placeholder="my-model" pattern="[A-Za-z0-9_-]+" required></label><label>Kind<select name="kind"><option value="model">AI model</option><option value="tool">MCP tool server</option><option value="service">HTTP service</option><option value="egress">Egress destination</option></select></label></div><label>Upstream base URL<input name="url" type="url" placeholder="http://localhost:11434" required></label><div class="form-row"><label>Protocol<select name="protocol"><option value="openai">OpenAI compatible</option><option value="anthropic">Anthropic</option><option value="ollama">Ollama</option></select></label><label>Model name<input name="model" placeholder="Provider model ID"></label></div><label>API key<input name="secret" type="password" placeholder="Optional · stored in the OS keyring" autocomplete="new-password"></label><div class="form-row"><label>Input USD / million tokens<input name="input_price" type="number" min="0" step="any" value="0"></label><label>Output USD / million tokens<input name="output_price" type="number" min="0" step="any" value="0"></label></div><label>Proxy route prefix<input name="prefix" placeholder="/v1" value="/v1"></label><button class="primary" type="submit">Connect & test →</button></form>',
  );
  $("#connect-form").onsubmit = async (event) => {
    event.preventDefault();
    const data = Object.fromEntries(new FormData(event.target));
    const button = $("button[type=submit]", event.target);
    button.disabled = true;
    try {
      let credential = null;
      if (data.secret) {
        const result = await api("/secrets/" + encodeURIComponent(data.name), {
          method: "POST",
          body: JSON.stringify({ value: data.secret }),
        });
        credential = result.reference;
      }
      const snapshot = structuredClone(state.snapshot);
      snapshot.targets ||= {};
      snapshot.targets[data.name] = {
        kind: data.kind,
        url: data.url,
        protocol: data.protocol,
        model: data.model || null,
        credential,
        input_microusd_per_token: Math.round(Number(data.input_price)),
        output_microusd_per_token: Math.round(Number(data.output_price)),
      };
      snapshot.routes ||= [];
      if (data.kind !== "tool")
        snapshot.routes.push({
          name: data.name,
          prefix: data.prefix || "/",
          target: data.name,
          methods: ["*"],
          policies: [],
          require_token: true,
          strip_prefix: false,
        });
      await testSnapshot(snapshot);
    } catch (error) {
      toast(error.message, true);
      button.disabled = false;
    }
  };
}
$("#add-connection").onclick = connectDialog;
function showApprovals() {
  modal(
    `<h2>Waiting for your decision</h2>${
      state.approvals
        .filter((approval) => approval.state === "pending")
        .map(
          (approval) =>
            `<article class="report-case"><h3>${escape(approval.request.name)}</h3><pre>${escape(JSON.stringify(approval.request.arguments, null, 2))}</pre><p class="muted">Expires ${new Date(approval.expires).toLocaleTimeString()}</p><div class="form-actions"><button data-approval="${approval.id}" data-allow="false" class="danger">Deny once</button><button data-approval="${approval.id}" data-allow="false" data-permanent="true" class="danger">Always deny</button><button data-approval="${approval.id}" data-allow="true" class="primary">Approve once</button></div></article>`,
        )
        .join("") || '<p class="muted">No pending approvals.</p>'
    }`,
  );
  document.querySelectorAll("[data-approval]").forEach(
    (button) =>
      (button.onclick = async () => {
        try {
          await api("/approvals/" + button.dataset.approval, {
            method: "POST",
            body: JSON.stringify({
              approved: button.dataset.allow === "true",
              permanent: button.dataset.permanent === "true",
            }),
          });
          $("#modal").close();
          await refresh();
          toast("Decision saved. The agent can retry the same call.");
        } catch (error) {
          toast(error.message, true);
        }
      }),
  );
}
$("#approval-button").onclick = showApprovals;

$("#open-assistant").onclick = () => {
  $("#assistant").classList.remove("hidden");
  $("#instruction").focus();
};
$("#close-assistant").onclick = () => $("#assistant").classList.add("hidden");
document.addEventListener("keydown", (event) => {
  if ((event.metaKey || event.ctrlKey) && event.key === "k") {
    event.preventDefault();
    $("#open-assistant").click();
  }
});
$("#assistant-form").onsubmit = async (event) => {
  event.preventDefault();
  const instruction = $("#instruction").value;
  const button = $("button[type=submit]", event.target);
  button.disabled = true;
  const message = document.createElement("div");
  message.className = "message";
  message.textContent = instruction;
  $("#conversation").append(message);
  try {
    const result = await api("/intent", {
      method: "POST",
      body: JSON.stringify({
        prompt: instruction,
        auto_apply: $("#autopilot").checked,
        mode: $("#assistant-mode").value,
      }),
    });
    const reply = document.createElement("div");
    reply.className = "message";
    reply.textContent = result.explanation || "Candidate ready";
    $("#conversation").append(reply);
    if (result.promotion) {
      await refresh();
      toast("Assistant change published");
    } else if (result.report) showReport(result.report);
    $("#instruction").value = "";
  } catch (error) {
    toast(error.message, true);
    const reply = document.createElement("p");
    reply.textContent = error.message;
    reply.className = "error";
    $("#conversation").append(reply);
  } finally {
    button.disabled = false;
  }
};
window.addEventListener("resize", drawGraph);
async function openWorkspace() {
  const auth = await fetch("/auth/status")
    .then((response) => response.json())
    .catch(() => ({}));
  $("#login-sso").classList.toggle("hidden", !auth.available);
  state.sso = auth.session;
  if (!state.token && !state.sso) {
    if (!$("#login").open) $("#login").showModal();
    return;
  }
  if (state.sso && !state.sso.operator) {
    $("#add-connection").classList.add("hidden");
    $("#open-assistant").classList.add("hidden");
  }
  await refresh();
  subscribe();
}
openWorkspace().catch((error) => toast(error.message, true));

async function discoverApps() {
  try {
    const clients = await api("/discovery");
    const targets = Object.keys(state.snapshot.targets || {});
    modal(
      `<span class="eyebrow">MAKE IT YOURS</span><h2>Your AI world, connected.</h2><p class="muted">Choose the models and applications you want to connect. Client changes have a private, reversible backup.</p>${clients.map((client) => (client.adapter === "local_model" ? `<article class="report-case"><h3>${escape(client.name)} ${client.running ? "· running" : ""}</h3>${client.models?.length ? `<label>Local model<select data-model="${escape(client.id)}">${client.models.map((model) => `<option>${escape(model)}</option>`).join("")}</select></label><button class="primary" data-connect-model="${escape(client.id)}">Connect this model</button>` : '<p class="muted">Start this model service and install a model to connect it.</p>'}</article>` : `<article class="report-case"><h3>${escape(client.name)}</h3><p class="muted">${escape(client.config_path)}</p><button data-connect-client="${escape(client.id)}" data-restore="${client.connected ? "true" : "false"}">${client.connected ? "Restore original settings" : "Connect application"}</button></article>`)).join("") || '<p class="muted">No local clients were found. Add a cloud model or service with Connect.</p>'}<div class="form-actions"><button id="finish-discovery">Done</button></div>`,
    );
    $("#finish-discovery").onclick = async () => {
      await api("/onboarding", { method: "POST", body: "{}" });
      $("#modal").close();
    };
    document.querySelectorAll("[data-connect-model]").forEach(
      (button) =>
        (button.onclick = async () => {
          button.disabled = true;
          try {
            const client = clients.find(
              (client) => client.id === button.dataset.connectModel,
            );
            const model = document.querySelector(
              `[data-model="${client.id}"]`,
            ).value;
            const snapshot = structuredClone(state.snapshot);
            snapshot.targets ||= {};
            snapshot.routes ||= [];
            const name = client.id + "-local";
            snapshot.targets[name] = {
              kind: "model",
              url: client.url,
              protocol: client.id === "ollama" ? "ollama" : "openai",
              model,
            };
            const route = {
              name: "local-ai",
              prefix: "/v1",
              methods: ["GET", "POST"],
              target: name,
              require_token: true,
              policies: [],
            };
            const index = snapshot.routes.findIndex(
              (route) => route.name === "local-ai",
            );
            if (index < 0) snapshot.routes.push(route);
            else snapshot.routes[index] = route;
            await testSnapshot(snapshot);
          } catch (error) {
            toast(error.message, true);
            button.disabled = false;
          }
        }),
    );
    document.querySelectorAll("[data-connect-client]").forEach(
      (button) =>
        (button.onclick = async () => {
          button.disabled = true;
          try {
            const result = await api(
              "/discovery/" + button.dataset.connectClient + "/connect",
              {
                method: "POST",
                body: JSON.stringify({
                  restore: button.dataset.restore === "true",
                }),
              },
            );
            await api("/onboarding", { method: "POST", body: "{}" });
            await refresh();
            await discoverApps();
            toast(
              result.restored
                ? "Original configuration restored. Managed access revoked."
                : "Application connected. Restart it to use your gateway.",
            );
          } catch (error) {
            toast(error.message, true);
            button.disabled = false;
          }
        }),
    );
  } catch (error) {
    toast(error.message, true);
  }
}

async function showSystemProxy() {
  const [config, tun] = await Promise.all([api("/system-proxy"), api("/desktop-tun")]);
  modal(`<h2>System integration</h2><p class="muted">Choose domains to send through Easegress using the operating system proxy.</p>
    <form id="system-proxy-form">
      ${config.services.length ? `<label>Network service<select name="service" required>${config.services.map((service) => `<option>${escape(service)}</option>`).join("")}</select></label>` : ""}
      <label>Domains or host:port entries<textarea name="authorities" required>${escape(config.authorities.join("\n"))}</textarea></label>
      <button class="primary" type="submit">${config.enabled ? "Update domains" : "Enable system proxy"}</button>
      ${config.enabled ? '<button id="restore-system-proxy" type="button">Restore system settings</button>' : ""}
    </form>
    ${tun.state !== "unavailable" ? '<button id="desktop-tun" type="button">Transparent TUN</button>' : ""}`);
  const transparent = $("#desktop-tun");
  if (transparent) transparent.onclick = () => showDesktopTun().catch((error) => toast(error.message, true));
  $("#system-proxy-form").onsubmit = async (event) => {
    event.preventDefault();
    const fields = new FormData(event.target);
    const authorities = fields
      .get("authorities")
      .split(/[\s,]+/)
      .filter(Boolean);
    try {
      await api("/system-proxy", {
        method: "POST",
        body: JSON.stringify({ authorities, service: fields.get("service") }),
      });
      await showSystemProxy();
      toast("System proxy configured");
    } catch (error) {
      toast(error.message, true);
    }
  };
  const restore = $("#restore-system-proxy");
  if (restore)
    restore.onclick = async () => {
      try {
        await api("/system-proxy/restore", { method: "POST", body: "{}" });
        await showSystemProxy();
        toast("System proxy restored");
      } catch (error) {
        toast(error.message, true);
      }
    };
}

async function showDesktopTun() {
  modal(`<h2>Transparent TUN</h2>
    <p class="muted">Route selected IP ranges through an HTTP CONNECT or SOCKS5 proxy.</p>
    <form id="desktop-tun-form">
      <label>Proxy address<input name="proxy" placeholder="socks5://192.0.2.10:1080" required></label>
      <label>Destination CIDRs<textarea name="routes" placeholder="203.0.113.0/24" required></textarea></label>
      <p id="desktop-tun-status" role="status"></p>
      <button id="start-desktop-tun" class="primary" type="submit">Start TUN</button>
      <button id="restore-desktop-tun" type="button">Restore routes</button>
    </form>`);
  const form = $("#desktop-tun-form");
  const start = $("#start-desktop-tun");
  const restore = $("#restore-desktop-tun");
  const status = $("#desktop-tun-status");
  let timer;
  const update = async () => {
    try {
      const current = await api("/desktop-tun");
      const labels = {
        idle: "System routing is restored.",
        starting: "Approve the system administrator prompt to start TUN.",
        active: `TUN active · ${current.adapter}`,
        restoring: "Restoring system routes…",
        failed: current.error,
      };
      status.textContent = labels[current.state] || "TUN is unavailable.";
      start.disabled = !["idle", "failed"].includes(current.state);
      restore.disabled = !["active", "starting"].includes(current.state);
    } catch (error) {
      status.textContent = error.message;
    }
    clearTimeout(timer);
    if (form.isConnected) timer = setTimeout(update, 700);
  };
  form.onsubmit = async (event) => {
    event.preventDefault();
    start.disabled = true;
    const fields = new FormData(form);
    try {
      await api("/desktop-tun", {
        method: "POST",
        body: JSON.stringify({
          proxy: fields.get("proxy").trim(),
          routes: fields.get("routes").split(/[\s,]+/).filter(Boolean),
        }),
      });
    } catch (error) {
      toast(error.message, true);
    }
    await update();
  };
  restore.onclick = async () => {
    restore.disabled = true;
    try {
      await api("/desktop-tun/restore", { method: "POST", body: "{}" });
    } catch (error) {
      toast(error.message, true);
    }
    await update();
  };
  await update();
}

async function showSharing() {
  const status = await api("/shares");
  const list = status.shares
    .map(
      (share) =>
        `<div class="list-item"><div class="grow">${escape(share.name)}<small>${escape(share.url)} · ${new Date(share.expires_at).toLocaleTimeString()}</small></div><button data-revoke-share="${escape(share.id)}">Revoke</button></div>`,
    )
    .join("");
  modal(
    `<h2>HTTPS shares</h2>${list}${status.available ? `<form id="share-form"><label>Name<input name="name" required maxlength="120"></label><div class="form-row"><label>Local service port<input name="local_port" type="number" min="1" max="65535" required></label><label>Lifetime in minutes<input name="minutes" type="number" min="1" max="1440" value="60" required></label></div><button class="primary">Create private link</button></form>` : '<p class="muted">Configure the HTTPS share listener, wildcard DNS and TLS certificate to start sharing.</p>'}`,
  );
  const form = $("#share-form");
  if (form)
    form.onsubmit = async (event) => {
      event.preventDefault();
      const fields = new FormData(event.target);
      try {
        const share = await api("/shares", {
          method: "POST",
          body: JSON.stringify({
            name: fields.get("name"),
            local_port: Number(fields.get("local_port")),
            ttl_seconds: Number(fields.get("minutes")) * 60,
          }),
        });
        modal(
          `<h2>Share created</h2><label>Link<input readonly value="${escape(share.url)}"></label><label>Username<input readonly value="guest"></label><label>Password shown once<input readonly value="${escape(share.password)}"></label><p class="muted">Expires ${new Date(share.expires_at).toLocaleString()}</p><button id="return-shares">Manage shares</button>`,
        );
        $("#return-shares").onclick = () =>
          showSharing().catch((error) => toast(error.message, true));
      } catch (error) {
        toast(error.message, true);
      }
    };
  document.querySelectorAll("[data-revoke-share]").forEach(
    (button) =>
      (button.onclick = async () => {
        try {
          await api("/shares/" + button.dataset.revokeShare + "/revoke", {
            method: "POST",
            body: "{}",
          });
          await showSharing();
        } catch (error) {
          toast(error.message, true);
        }
      }),
  );
}

async function showRecipes() {
  const recipes = await api("/recipes");
  modal(`<h2>Recipes</h2>${recipes.map((recipe) => `<div class="list-item"><div class="grow">${escape(recipe.recipe.name)} ${escape(recipe.recipe.version)}<small>${escape(recipe.routes.join(", "))}</small></div></div>`).join("")}
    <form id="recipe-form"><label>Recipe package<input name="recipe" type="file" accept=".json,application/json" required></label>
    <label>Routes<select name="routes" multiple required>${(state.snapshot.routes || []).map((route) => `<option>${escape(route.name)}</option>`).join("")}</select></label>
    <button class="primary">Validate and preview</button></form>`);
  $("#recipe-form").onsubmit = async (event) => {
    event.preventDefault();
    const fields = new FormData(event.target);
    try {
      const recipe = JSON.parse(await fields.get("recipe").text());
      const report = await api("/recipes/stage", {
        method: "POST",
        body: JSON.stringify({ recipe, routes: fields.getAll("routes") }),
      });
      showReport(report);
    } catch (error) {
      toast(error.message, true);
    }
  };
}
