export function escapeHtml(value) {
  return String(value ?? '')
    .replaceAll('&', '&amp;')
    .replaceAll('<', '&lt;')
    .replaceAll('>', '&gt;')
    .replaceAll('"', '&quot;')
    .replaceAll("'", '&#39;');
}

const STYLE = `
  :root { color-scheme: light dark; --fg: #1c1c1e; --bg: #f5f5f7; --card: #fff; --muted: #6b7280; --line: #e5e7eb; --accent: #2563eb; --ok: #15803d; --off: #9ca3af; }
  @media (prefers-color-scheme: dark) { :root { --fg: #f3f4f6; --bg: #111827; --card: #1f2937; --muted: #9ca3af; --line: #374151; --accent: #60a5fa; --ok: #4ade80; --off: #6b7280; } }
  * { box-sizing: border-box; }
  body { margin: 0; font-family: ui-sans-serif, system-ui, -apple-system, "Segoe UI", sans-serif; color: var(--fg); background: var(--bg); }
  header { display: flex; align-items: center; justify-content: space-between; padding: 1rem 1.5rem; border-bottom: 1px solid var(--line); background: var(--card); }
  header h1 { margin: 0; font-size: 1.1rem; letter-spacing: 0.02em; }
  main { max-width: 960px; margin: 0 auto; padding: 1.5rem; }
  .card { background: var(--card); border: 1px solid var(--line); border-radius: 10px; padding: 1.25rem; margin-bottom: 1.25rem; }
  h2 { margin-top: 0; font-size: 1rem; }
  table { width: 100%; border-collapse: collapse; font-size: 0.92rem; }
  th, td { text-align: left; padding: 0.6rem 0.5rem; border-bottom: 1px solid var(--line); }
  th { color: var(--muted); font-weight: 600; font-size: 0.78rem; text-transform: uppercase; letter-spacing: 0.04em; }
  .badge { display: inline-block; padding: 0.15rem 0.55rem; border-radius: 999px; font-size: 0.78rem; font-weight: 600; }
  .badge.online { background: color-mix(in srgb, var(--ok) 18%, transparent); color: var(--ok); }
  .badge.offline { background: color-mix(in srgb, var(--off) 22%, transparent); color: var(--off); }
  input, select, button { font: inherit; padding: 0.5rem 0.65rem; border-radius: 7px; border: 1px solid var(--line); background: var(--card); color: var(--fg); }
  button { background: var(--accent); color: #fff; border-color: transparent; cursor: pointer; }
  button.link { background: transparent; color: var(--muted); border: none; padding: 0.2rem 0.35rem; }
  button.danger { background: transparent; color: #dc2626; border-color: currentColor; }
  form.inline { display: flex; flex-wrap: wrap; gap: 0.6rem; align-items: center; }
  code { background: color-mix(in srgb, var(--fg) 8%, transparent); padding: 0.15rem 0.35rem; border-radius: 5px; word-break: break-all; }
  .muted { color: var(--muted); }
  .error { color: #dc2626; }
  pre { background: color-mix(in srgb, var(--fg) 8%, transparent); padding: 0.75rem; border-radius: 7px; overflow-x: auto; }
`;

function layout(title, user, body) {
  const nav = user
    ? `<span class="muted">${escapeHtml(user.username)}</span>
       <form method="POST" action="/logout" style="display:inline"><button class="link" type="submit">Log out</button></form>`
    : '';
  return `<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>${escapeHtml(title)} · Pilcrow</title>
  <style>${STYLE}</style>
</head>
<body>
  <header>
    <h1>Pilcrow ¶</h1>
    <div>${nav}</div>
  </header>
  <main>${body}</main>
</body>
</html>`;
}

export function loginPage(error = null) {
  return layout(
    'Log in',
    null,
    `<div class="card" style="max-width:380px;margin:3rem auto">
      <h2>Panel login</h2>
      ${error ? `<p class="error">${escapeHtml(error)}</p>` : ''}
      <form method="POST" action="/login">
        <p><label>Username<br><input name="username" autocomplete="username" required style="width:100%"></label></p>
        <p><label>Password<br><input name="password" type="password" autocomplete="current-password" required style="width:100%"></label></p>
        <button type="submit">Log in</button>
      </form>
    </div>`
  );
}

export function machineRows(machines) {
  if (!machines.length) {
    return '<tr><td colspan="5" class="muted">No machines enrolled yet. Create an enrolment token below.</td></tr>';
  }
  return machines
    .map((m) => {
      const status = m.online
        ? '<span class="badge online">online</span>'
        : '<span class="badge offline">offline</span>';
      const lastSeen = m.lastSeenAt
        ? `<span data-last-seen="${m.lastSeenAt}">${new Date(m.lastSeenAt).toISOString()}</span>`
        : '<span class="muted">never</span>';
      return `<tr data-machine-id="${escapeHtml(m.id)}">
        <td><strong>${escapeHtml(m.name)}</strong><br><span class="muted">${escapeHtml(m.hostname || '')} ${escapeHtml(m.os || '')}</span></td>
        <td>${status}</td>
        <td>${lastSeen}</td>
        <td>${escapeHtml(m.nodeVersion || '—')}</td>
        <td><button class="danger" type="button" data-revoke="${escapeHtml(m.id)}">Revoke</button></td>
      </tr>`;
    })
    .join('');
}

export function machinesPage(user, machines) {
  return layout(
    'Machines',
    user,
    `<div class="card">
      <h2>Machines</h2>
      <table>
        <thead><tr><th>Machine</th><th>Status</th><th>Last seen</th><th>Node</th><th></th></tr></thead>
        <tbody id="machines-rows">${machineRows(machines)}</tbody>
      </table>
    </div>
    <div class="card">
      <h2>Enrol a machine</h2>
      <p class="muted">One-time token. Valid until used or expired.</p>
      <form class="inline" method="POST" action="/tokens">
        <input name="label" placeholder="Label (e.g. work laptop)" maxlength="80">
        <select name="ttl_hours">
          <option value="0.25" selected>expires in 15 minutes</option>
          <option value="1">expires in 1 hour</option>
          <option value="24">expires in 24 hours</option>
          <option value="168">expires in 7 days</option>
        </select>
        <button type="submit">Create token</button>
      </form>
    </div>
    <script>
      function escapeHtml(v) {
        return String(v ?? '').replace(/[&<>"']/g, c => ({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}[c]));
      }
      function fmtLastSeen(ts) {
        if (!ts) return '<span class="muted">never</span>';
        return '<span title="' + new Date(ts).toISOString() + '">' + new Date(ts).toLocaleString() + '</span>';
      }
      async function refresh() {
        try {
          const res = await fetch('/api/machines');
          if (!res.ok) return;
          const { machines } = await res.json();
          const tbody = document.getElementById('machines-rows');
          if (!machines.length) {
            tbody.innerHTML = '<tr><td colspan="5" class="muted">No machines enrolled yet. Create an enrolment token below.</td></tr>';
            return;
          }
          tbody.innerHTML = machines.map(m => '<tr data-machine-id="' + escapeHtml(m.id) + '">' +
            '<td><strong>' + escapeHtml(m.name) + '</strong><br><span class="muted">' + escapeHtml(m.hostname || '') + ' ' + escapeHtml(m.os || '') + '</span></td>' +
            '<td>' + (m.online ? '<span class="badge online">online</span>' : '<span class="badge offline">offline</span>') + '</td>' +
            '<td>' + fmtLastSeen(m.lastSeenAt) + '</td>' +
            '<td>' + escapeHtml(m.nodeVersion || '—') + '</td>' +
            '<td><button class="danger" type="button" data-revoke="' + escapeHtml(m.id) + '">Revoke</button></td>' +
            '</tr>').join('');
        } catch {}
      }
      document.addEventListener('click', async (ev) => {
        const btn = ev.target.closest('[data-revoke]');
        if (!btn) return;
        if (!confirm('Revoke this machine key? The node will be disconnected.')) return;
        await fetch('/api/machines/' + encodeURIComponent(btn.dataset.revoke), { method: 'DELETE' });
        refresh();
      });
      setInterval(refresh, 3000);
    </script>`
  );
}

export function tokenPage(user, token, expiresAt) {
  const command = `pilcrow-node enroll --panel ${escapeHtml('https://your-panel-host')} --token ${escapeHtml(token)} --name <machine-name>`;
  return layout(
    'Enrolment token',
    user,
    `<div class="card">
      <h2>Enrolment token created</h2>
      <p>This token is shown once and works for a single enrolment. Expires ${escapeHtml(new Date(expiresAt).toISOString())}.</p>
      <pre>${escapeHtml(token)}</pre>
      <p class="muted">On the machine, run:</p>
      <pre>${command}</pre>
      <p><a href="/machines">Back to machines</a></p>
    </div>`
  );
}
