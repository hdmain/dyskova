'use strict';
// Dyskova web panel. Text always goes through DOM nodes, never through HTML.

const app = document.getElementById('app');
let me = null;      // answer of /api/state
let timer = null;   // refresh of the current page
let visit = 0;      // grows with every page change, so late answers are dropped

// ----- helpers ---------------------------------------------------------------

function h(tag, attrs, ...children) {
  const node = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs || {})) {
    if (v == null || v === false) continue;
    if (k.startsWith('on')) node.addEventListener(k.slice(2), v);
    else if (k in node && k !== 'list' && k !== 'form') node[k] = v;
    else node.setAttribute(k, v === true ? '' : v);
  }
  node.append(...children.flat().filter((c) => c != null && c !== false));
  return node;
}

function s(tag, attrs, ...children) {
  const node = document.createElementNS('http://www.w3.org/2000/svg', tag);
  for (const [k, v] of Object.entries(attrs || {})) node.setAttribute(k, v);
  node.append(...children);
  return node;
}

const ICONS = {
  dashboard: 'M3 13a9 9 0 0 1 18 0M12 13l4-4M5 18h14',
  storage: 'M4 6c0-1.700 3.600-3 8-3s8 1.300 8 3-3.600 3-8 3-8-1.300-8-3zM4 6v12c0 1.700 3.600 3 8 3s8-1.300 8-3V6M4 12c0 1.700 3.600 3 8 3s8-1.300 8-3',
  access: 'M9 11a4 4 0 1 0 0-8 4 4 0 0 0 0 8zM2 21c0-4 3-6.500 7-6.500s7 2.500 7 6.500M16 3.500a4 4 0 0 1 0 7M18 15c2.500.8 4 3 4 6',
  system: 'M4 6h16M4 12h16M4 18h16M8 4v4M16 10v4M10 16v4',
  account: 'M12 12a4.500 4.500 0 1 0 0-9 4.500 4.500 0 0 0 0 9zM4 21c0-4.500 3.500-7 8-7s8 2.500 8 7',
  add: 'M12 5v14M5 12h14', edit: 'M4 20h4L19 9l-4-4L4 16zM13 7l4 4', remove: 'M5 7h14M10 4h4M7 7l1 13h8l1-13',
  refresh: 'M20 11a8 8 0 1 0-2 6M20 5v6h-6', restore: 'M4 12a8 8 0 1 1 3 6.200M4 6v6h6', test: 'M5 12l5 5L20 7',
  menu: 'M4 6h16M4 12h16M4 18h16', exit: 'M10 4H5v16h5M14 8l4 4-4 4M18 12H9', arrow: 'M6 9l6 6 6-6',
  ok: 'M5 12l5 5L20 7', warn: 'M12 4L2.500 20h19zM12 10v4M12 17v.1', bad: 'M6 6l12 12M18 6L6 18', off: 'M5 12h14',
  close: 'M6 6l12 12M18 6L6 18', key: 'M14 10a4 4 0 1 0-3 3.900L13 16h2v2h2v2h3v-3l-6.300-6.300', stop: 'M12 21a9 9 0 1 0 0-18 9 9 0 0 0 0 18zM6 6l12 12',
};
const icon = (name) => s('svg', { class: 'icon', viewBox: '0 0 24 24', 'aria-hidden': 'true' }, s('path', { d: ICONS[name] }));

const badge = (kind, text) => h('span', { className: `badge ${{ ok: 'good', warn: 'warn', bad: 'bad', off: 'muted' }[kind]}` }, icon(kind), text);

function bytes(n) {
  if (n == null) return '–';
  const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB', 'PiB'];
  let i = 0;
  while (n >= 1024 && i < units.length - 1) { n /= 1024; i++; }
  return `${i && n < 100 ? n.toFixed(1) : Math.round(n)} ${units[i]}`;
}
const counted = (n, one, many = `${one}s`) => `${n.toLocaleString()} ${n === 1 ? one : many}`;
const percent = (part, whole) => (whole ? `${Math.round((part / whole) * 100)} %` : '–');
const date = (secs) => (secs ? new Date(secs * 1000).toLocaleString([], { dateStyle: 'medium', timeStyle: 'short' }) : 'never');
function ago(secs) {
  if (!secs) return 'never';
  const d = Math.max(0, Date.now() / 1000 - secs);
  if (d < 60) return 'just now';
  if (d < 3600) return `${Math.floor(d / 60)} min ago`;
  if (d < 86400) return `${Math.floor(d / 3600)} h ago`;
  return date(secs);
}

class Refused extends Error {
  constructor(message, status) { super(message); this.status = status; }
}

async function api(method, path, body) {
  const headers = {};
  if (body !== undefined) headers['content-type'] = 'application/json';
  if (me && me.session) headers['x-dyskova-csrf'] = me.session.csrf;
  let response;
  try {
    response = await fetch(`/api${path}`, { method, headers, body: body === undefined ? undefined : JSON.stringify(body) });
  } catch {
    throw new Refused('The server cannot be reached.', 0);
  }
  let data = {};
  try { data = await response.json(); } catch { /* an error without details */ }
  if (response.ok) return data;
  if (response.status === 401 && me && me.session) { me = null; start(); }
  const text = data.error || `The server answered with error ${response.status}`;
  throw new Refused(text[0].toUpperCase() + text.slice(1) + (/[.!?]$/.test(text) ? '' : '.'), response.status);
}

function toast(text) {
  const node = h('div', { className: 'toast' }, text);
  document.getElementById('toasts').append(node);
  setTimeout(() => node.remove(), 4000);
}

const isAdmin = () => me.session.role === 'admin';

// ----- forms and dialogs -----------------------------------------------------

// Field: { name, label, type, value, options, hint, required, show(values) }
function buildForm(fields, submitText, submit, extra) {
  const inputs = {};
  const rows = [];
  const error = h('p', { className: 'form-error', role: 'alert' });
  const read = () => Object.fromEntries(fields.map((f) => [f.name, inputs[f.name].read()]));
  const update = () => { const v = read(); for (const r of rows) if (r.show) r.node.classList.toggle('hidden', !r.show(v)); };
  for (const f of fields) {
    const made = makeInput(f);
    inputs[f.name] = made;
    const node = made.whole || h('label', { className: 'field' }, h('span', {}, f.label), made.node, f.hint && h('small', {}, f.hint));
    rows.push({ node, show: f.show });
  }
  const button = h('button', { className: 'btn primary', type: 'submit' }, submitText);
  const form = h('form', {
    noValidate: true, oninput: update,
    onsubmit: async (e) => {
      e.preventDefault();
      error.textContent = '';
      const values = read();
      for (const f of fields) {
        if (f.required && !values[f.name] && (!f.show || f.show(values))) {
          error.textContent = `Fill in "${f.label}".`;
          form.querySelector(`[name="${f.name}"]`)?.focus();
          return;
        }
      }
      button.disabled = true;
      try { await submit(values); } catch (x) { error.textContent = x.message; } finally { button.disabled = false; }
    },
  }, rows.map((r) => r.node), error, h('div', { className: 'actions' }, extra, button));
  update();
  return form;
}

const UNITS = [['MiB', 2 ** 20], ['GiB', 2 ** 30], ['TiB', 2 ** 40]];

function makeInput(f) {
  if (f.type === 'check') {
    const box = h('input', { type: 'checkbox', name: f.name, checked: !!f.value });
    return { read: () => box.checked, whole: h('label', { className: 'check' }, box, h('span', {}, f.label, f.hint && h('small', { className: 'hint' }, h('br'), f.hint))) };
  }
  if (f.type === 'checks') {
    const boxes = f.options.map(([value, label]) => [value, label, h('input', { type: 'checkbox', name: `${f.name}-${value}`, checked: f.value.includes(value) })]);
    return {
      read: () => boxes.filter((b) => b[2].checked).map((b) => b[0]),
      whole: h('div', { className: 'field' }, h('span', {}, f.label), boxes.map(([, label, box]) => h('label', { className: 'check' }, box, label)), f.hint && h('small', {}, f.hint)),
    };
  }
  if (f.type === 'folders') {
    const boxes = f.options.map(([value]) => [value, h('input', { type: 'text', name: `${f.name}-${value}`, value: Object.keys(f.value).find((k) => f.value[k] === value) || '', 'aria-label': `Folder for ${value}` })]);
    return {
      read: () => { const m = Object.fromEntries(boxes.filter((b) => b[1].value.trim()).map((b) => [b[1].value.trim(), b[0]])); return Object.keys(m).length ? m : null; },
      whole: h('div', { className: 'field' }, h('span', {}, f.label), boxes.map(([value, box]) => h('label', { className: 'pair even' }, h('span', {}, value), box)), h('small', {}, f.hint)),
    };
  }
  if (f.type === 'select') {
    const node = h('select', { name: f.name }, f.options.map(([value, label]) => h('option', { value }, label)));
    if (f.value != null) node.value = f.value;
    return { node, read: () => node.value };
  }
  if (f.type === 'size') {
    const unit = [...UNITS].reverse().find(([, u]) => f.value >= u && f.value % u === 0) || UNITS[1];
    const number = h('input', { type: 'number', name: f.name, min: f.zero ? 0 : 1, step: 'any', value: f.value ? f.value / unit[1] : f.zero ? 0 : '' });
    const select = h('select', { 'aria-label': `${f.label}, unit`, name: `${f.name}-unit` }, UNITS.map(([n, u]) => h('option', { value: u }, n + (f.per || ''))));
    select.value = unit[1];
    return { node: h('div', { className: 'pair' }, number, select), read: () => Math.round(Number(number.value) * Number(select.value)) };
  }
  const node = h('input', { type: f.type || 'text', name: f.name, value: f.value ?? '', autocomplete: f.autocomplete || 'off', spellcheck: false, min: f.min, max: f.max, placeholder: f.placeholder || '' });
  return { node, read: () => (f.type === 'number' ? Number(node.value) : f.type === 'password' ? node.value : node.value.trim()) };
}

function dialog(title, content, wide) {
  const box = h('dialog', { className: wide ? 'wide' : '', 'aria-label': title, onclose: () => box.remove() },
    h('header', {}, h('h2', {}, title), h('button', { type: 'button', 'aria-label': 'Close', onclick: () => box.close() }, icon('close'))),
    h('div', { className: 'body' }, content));
  document.body.append(box);
  box.showModal();
  return box;
}

function formDialog(title, fields, submitText, submit, intro) {
  let box;
  const cancel = h('button', { className: 'btn', type: 'button', onclick: () => box.close() }, 'Cancel');
  const form = buildForm(fields, submitText, async (v) => { await submit(v); box.close(); }, cancel);
  box = dialog(title, [intro && h('p', {}, intro), form]);
  return box;
}

const ask = (title, text, button, action) => formDialog(title, [], button, action, text);

// ----- data tables -----------------------------------------------------------

// Column: { title, value(row) for sorting, show(row), right }
// Tool: { text, icon, run(row), needs(row) } - tools with `needs` work on the selected row.
function table({ columns, tools = [], load, empty, key = (r) => r.id, extra, foot, refresh = 0 }) {
  const mine = visit;
  let list = [];
  let selected = null;
  let sort = { column: 0, up: true };
  const body = h('tbody');
  const count = h('span');
  const footer = h('div', { className: 'foot' }, count, foot);
  const none = h('div', { className: 'empty' }, 'Loading…');
  const current = () => list.find((r) => key(r) === selected);
  const buttons = tools.map((t) => ({
    t, node: h('button', { className: 'btn', type: 'button', onclick: async () => {
      try { await t.run(t.needs ? current() : undefined); } catch (e) { toast(e.message); }
    } }, icon(t.icon), t.text),
  }));
  const heads = columns.map((c, i) => h('th', { className: c.right ? 'right' : '', scope: 'col' },
    c.value ? h('button', { type: 'button', onclick: () => { sort = { column: i, up: sort.column === i ? !sort.up : true }; draw(); } }, c.title) : c.title));
  function draw() {
    const { value } = columns[sort.column];
    const rows = [...list];
    if (value) rows.sort((a, b) => { const [x, y] = [value(a), value(b)]; return (typeof x === 'string' ? x.localeCompare(y) : x - y) * (sort.up ? 1 : -1); });
    heads.forEach((n, i) => (i === sort.column && value ? n.setAttribute('aria-sort', sort.up ? 'ascending' : 'descending') : n.removeAttribute('aria-sort')));
    const pickable = tools.some((t) => t.needs);
    body.replaceChildren(...rows.map((r) => {
      const pick = () => { selected = selected === key(r) ? null : key(r); draw(); };
      return h('tr', pickable ? { className: 'pick', tabIndex: 0, 'aria-selected': String(selected === key(r)), onclick: pick,
        onkeydown: (e) => { if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); pick(); } } } : {},
      columns.map((c) => h('td', { className: c.right ? 'right num' : '' }, c.show(r))));
    }));
    none.classList.toggle('hidden', list.length > 0);
    none.textContent = empty;
    count.textContent = counted(list.length, 'entry', 'entries');
    const row = current();
    for (const { t, node } of buttons) node.disabled = !!t.needs && !(row && t.needs(row));
  }
  async function reload() {
    try {
      const data = await load();
      if (mine !== visit) return;
      list = data;
      if (document.activeElement?.closest('tbody') !== body || selected == null) draw(); else { draw(); body.querySelector('[aria-selected=true]')?.focus(); }
    } catch (e) {
      if (mine !== visit) return;
      none.classList.remove('hidden');
      none.textContent = e.message;
    }
  }
  const bar = h('div', { className: 'toolbar' }, buttons.map((b) => b.node),
    h('button', { className: 'btn', type: 'button', onclick: reload }, icon('refresh'), 'Refresh'), h('span', { className: 'space' }), extra);
  for (const { t, node } of buttons) node.disabled = !!t.needs;
  reload();
  if (refresh) every(refresh, reload);
  return { node: h('section', { className: 'panel' }, bar, h('div', { className: 'scroll' }, h('table', {}, h('thead', {}, h('tr', {}, heads)), body)), none, footer), reload };
}

function every(secs, run) {
  clearInterval(timer);
  timer = setInterval(() => { if (!document.hidden) run(); }, secs * 1000);
}

// ----- pages -----------------------------------------------------------------

const PAGES = {
  dashboard: { title: 'Dashboard', icon: 'dashboard', draw: dashboardPage },
  disks: { title: 'Virtual disks', group: 'Data', draw: disksPage },
  storages: { title: 'Storage', group: 'Data', admin: true, draw: storagesPage },
  uploads: { title: 'Upload links', group: 'Data', draw: uploadsPage },
  trash: { title: 'Trash', group: 'Data', draw: trashPage },
  backups: { title: 'Backups', group: 'Data', admin: true, draw: backupsPage },
  proxmox: { title: 'Proxmox', group: 'Data', draw: proxmoxPage },
  devices: { title: 'Devices', group: 'Access', draw: devicesPage },
  users: { title: 'Users', group: 'Access', admin: true, draw: usersPage },
  logs: { title: 'Logs', group: 'System', admin: true, draw: logsPage },
  settings: { title: 'Settings', group: 'System', admin: true, draw: settingsPage },
  account: { title: 'My account', icon: 'account', draw: accountPage },
};
const GROUP_ICONS = { Data: 'storage', Access: 'access', System: 'system' };

function tile(label, value, detail) {
  return h('div', { className: 'panel tile' }, h('div', { className: 'label' }, label), h('div', { className: 'value' }, value), h('div', { className: 'muted' }, detail));
}

function meter(part, whole, label) {
  const fill = h('i');
  fill.style.width = `${whole ? Math.min(100, (part / whole) * 100) : 0}%`;
  return h('div', { className: 'cell-meter' }, h('span', { className: 'num' }, label),
    h('div', { className: 'meter', role: 'img', 'aria-label': percent(part, whole) }, fill));
}

async function dashboardPage(main) {
  const mine = visit;
  const box = h('div');
  main.append(box);
  async function reload() {
    let d;
    try { d = await api('GET', '/dashboard'); } catch (e) {
      if (mine === visit) box.replaceChildren(h('div', { className: 'note error' }, icon('warn'), e.message));
      return;
    }
    if (mine !== visit) return;
    const open = box.querySelector('details')?.open;
    const sum = (k) => d.caches.reduce((a, c) => a + (c.stats[k] || 0), 0);
    const reads = sum('hits') + sum('misses');
    const used = d.disks.reduce((a, x) => a + x.used - x.backups, 0);
    const parts = [h('div', { className: 'tiles' },
      tile('Pending uploads', bytes(sum('pending_bytes')), `${counted(sum('pending_ops'), 'change')} waiting`),
      tile('Cache hit rate', percent(sum('hits'), reads), reads ? `${sum('hits').toLocaleString()} of ${reads.toLocaleString()} reads` : 'no reads yet'),
      tile('Cache in use', bytes(sum('cache_used')), `of ${bytes(sum('cache_limit'))} on all devices`),
      tile('Files', bytes(used), `${counted(d.disks.reduce((a, x) => a + x.files, 0), 'file')} on ${counted(d.disks.length, 'disk')}`),
      tile('Devices online', String(d.devices_online), `of ${d.devices} paired`))];
    if (d.backup && !d.backup.enabled) parts.unshift(h('div', { className: 'note' }, icon('warn'), 'Metadata backups are off. If this server is lost, the files cannot be put together again.'));
    if (d.backup && d.backup.error) parts.unshift(h('div', { className: 'note error' }, icon('warn'), `The last metadata backup failed: ${d.backup.error}`));
    for (const x of (d.storages || []).filter((x) => x.error)) parts.unshift(h('div', { className: 'note error' }, icon('warn'), `Storage ${x.name} is not available: ${x.error}${waiting(x)}`));
    if (d.traffic) parts.push(h('section', { className: 'panel' }, h('h2', {}, 'Transfer in the last hour'), h('div', { className: 'body' }, trafficChart(d.traffic, open))));
    parts.push(h('section', { className: 'panel' }, h('h2', {}, 'Caches'), d.caches.length ? h('div', { className: 'scroll' }, h('table', {},
      h('thead', {}, h('tr', {}, ['Device', 'Disk', 'State', 'Cache usage', 'Hit rate', 'Pending', 'Always local'].map((t, i) => h('th', { className: i > 4 ? 'right' : '' }, t)))),
      h('tbody', {}, d.caches.map((c) => h('tr', {}, h('td', {}, c.device, isAdmin() && h('span', { className: 'muted' }, ` (${c.user})`)), h('td', {}, c.disk),
        h('td', {}, c.online ? badge('ok', 'Online') : badge('off', ago(c.at))),
        h('td', {}, meter(c.stats.cache_used, c.stats.cache_limit, `${bytes(c.stats.cache_used)} of ${bytes(c.stats.cache_limit)}`)),
        h('td', {}, meter(c.stats.hits, c.stats.hits + c.stats.misses, percent(c.stats.hits, c.stats.hits + c.stats.misses))),
        h('td', { className: 'right num' }, bytes(c.stats.pending_bytes)), h('td', { className: 'right num' }, bytes(c.stats.pinned_bytes))))))) : h('div', { className: 'empty' }, 'No device has mounted a disk yet. Pair one on the Devices page.')));
    parts.push(h('section', { className: 'panel' }, h('h2', {}, 'Virtual disks'), d.disks.length ? h('div', { className: 'scroll' }, h('table', {},
      h('thead', {}, h('tr', {}, ['Disk', 'Usage', 'Files'].map((t, i) => h('th', { className: i > 1 ? 'right' : '' }, t)))),
      h('tbody', {}, d.disks.map((x) => h('tr', {}, h('td', {}, x.name), h('td', {}, meter(x.used, x.size, `${bytes(x.used)} of ${bytes(x.size)}`)), h('td', { className: 'right num' }, x.files.toLocaleString())))))) : h('div', { className: 'empty' }, 'There is no virtual disk yet.')));
    box.replaceChildren(...parts);
  }
  await reload();
  if (mine === visit) every(5, reload);
}

function trafficChart(samples, open) {
  const [W, H, L, R, T, B] = [900, 210, 74, 14, 10, 24];
  if (samples.length < 2) return h('p', { className: 'muted' }, 'The chart appears after the server has run for half a minute.');
  const end = samples[samples.length - 1].at;
  const from = end - 3600;
  const top = Math.max(1024, ...samples.map((p) => Math.max(p.received, p.sent)));
  let unit = 1024; while (unit * 1024 <= top) unit *= 1024;
  const step = [1, 2, 4, 8, 16, 32, 64, 128, 256, 512].find((n) => n * unit * 4 >= top) * unit;
  const max = step * 4;
  const y = (v) => T + (1 - v / max) * (H - T - B);
  const svg = s('svg', { viewBox: `0 0 ${W} ${H}`, role: 'img', 'aria-label': 'Received and sent data per second in the last hour' });
  const plot = h('div', { className: 'chart' });
  const draw = () => {
    // Drawn in real pixels, so text is not stretched.
    const width = Math.max(320, plot.clientWidth || W);
    svg.setAttribute('viewBox', `0 0 ${width} ${H}`);
    const px = (at) => L + ((at - from) / 3600) * (width - L - R);
    const nodes = [];
    for (let i = 0; i <= 4; i++) {
      nodes.push(s('line', { class: 'grid', x1: L, x2: width - R, y1: y(step * i), y2: y(step * i) }));
      nodes.push(s('text', { class: 'axis', x: L - 8, y: y(step * i) + 4, 'text-anchor': 'end' }, i ? `${bytes(step * i)}/s` : '0'));
    }
    for (let m = 60; m >= 0; m -= width < 500 ? 30 : 15) nodes.push(s('text', { class: 'axis', x: px(end - m * 60), y: H - 6, 'text-anchor': m === 0 ? 'end' : m === 60 ? 'start' : 'middle' }, m ? `${m} min ago` : 'now'));
    for (const [k, c] of [['received', 'l1'], ['sent', 'l2']]) nodes.push(s('path', { class: `line ${c}`, d: samples.map((p, i) => `${i ? 'L' : 'M'}${px(p.at).toFixed(1)} ${y(p[k]).toFixed(1)}`).join('') }));
    const cross = s('g', { visibility: 'hidden' });
    nodes.push(cross);
    svg.replaceChildren(...nodes);
    svg.onpointermove = (e) => {
      const at = from + ((e.offsetX - L) / (width - L - R)) * 3600;
      const p = samples.reduce((a, b) => (Math.abs(b.at - at) < Math.abs(a.at - at) ? b : a));
      cross.replaceChildren(s('line', { class: 'cross', x1: px(p.at), x2: px(p.at), y1: T, y2: H - B }),
        s('circle', { class: 'dot d1', cx: px(p.at), cy: y(p.received), r: 5 }), s('circle', { class: 'dot d2', cx: px(p.at), cy: y(p.sent), r: 5 }));
      cross.setAttribute('visibility', 'visible');
      tip.replaceChildren(h('div', { className: 'muted' }, new Date(p.at * 1000).toLocaleTimeString()), h('div', {}, h('b', {}, `${bytes(p.received)}/s`), ' received'), h('div', {}, h('b', {}, `${bytes(p.sent)}/s`), ' sent'));
      tip.classList.remove('hidden');
      const left = px(p.at) > width / 2;
      tip.style.left = left ? '' : `${px(p.at) + 12}px`;
      tip.style.right = left ? `${width - px(p.at) + 12}px` : '';
    };
    svg.onpointerleave = () => { cross.setAttribute('visibility', 'hidden'); tip.classList.add('hidden'); };
  };
  const tip = h('div', { className: 'tip hidden' });
  plot.append(svg, tip);
  requestAnimationFrame(draw);
  new ResizeObserver(draw).observe(plot);
  return [h('div', { className: 'legend' }, h('span', {}, h('i', { className: 's1' }), 'Received from devices'), h('span', {}, h('i', { className: 's2' }), 'Sent to devices')), plot,
    h('details', { open: !!open }, h('summary', {}, 'Show as a table'), h('div', { className: 'scroll' }, h('table', {},
      h('thead', {}, h('tr', {}, h('th', {}, 'Time'), h('th', { className: 'right' }, 'Received'), h('th', { className: 'right' }, 'Sent'))),
      h('tbody', {}, [...samples].reverse().map((p) => h('tr', {}, h('td', {}, new Date(p.at * 1000).toLocaleTimeString()), h('td', { className: 'right num' }, `${bytes(p.received)}/s`), h('td', { className: 'right num' }, `${bytes(p.sent)}/s`)))))))];
}

async function disksPage(main) {
  const t = table({
    empty: isAdmin() ? 'There is no virtual disk yet. Create one to get started.' : 'You have no virtual disk yet. Ask an administrator for one.',
    load: () => api('GET', '/disks'), refresh: 15,
    columns: [
      { title: 'Name', value: (d) => d.name, show: (d) => d.name },
      { title: 'Usage', value: (d) => d.used / d.size, show: (d) => meter(d.used, d.size, `${bytes(d.used)} of ${bytes(d.size)}`) },
      { title: 'Files', right: true, value: (d) => d.files, show: (d) => d.files.toLocaleString() },
      { title: 'Stored', right: true, value: (d) => d.stored, show: (d) => bytes(d.stored) },
      { title: 'Storage', value: (d) => d.storage, show: (d) => d.storage },
      { title: 'Owner', value: (d) => d.owner, show: (d) => d.owner },
      { title: 'Shared with', show: (d) => d.access.map((a) => a.name).join(', ') || '–' },
    ],
    tools: isAdmin() ? [
      { text: 'Create', icon: 'add', run: async () => {
        const [people, stores] = await Promise.all([api('GET', '/users'), api('GET', '/storages')]);
        const usable = stores.filter((x) => x.for_disks);
        if (!usable.length) { ask('No storage yet', 'A disk needs a storage. External storage also needs an encryption layer on top.', 'Open storage', async () => { location.hash = 'storages'; }); return; }
        formDialog('Create virtual disk', [
          { name: 'name', label: 'Name', required: true },
          { name: 'size', label: 'Size shown to devices', type: 'size', value: 500 * 2 ** 30, required: true },
          { name: 'storage', label: 'Storage', type: 'select', options: usable.map((x) => [x.name, `${x.name} (${KINDS[x.kind].title})`]) },
          { name: 'owner', label: 'Owner', type: 'select', value: me.session.id, options: people.map((u) => [u.id, u.name]) },
        ], 'Create', async (v) => { await api('POST', '/disks', v); toast('Disk created'); t.reload(); });
      } },
      { text: 'Edit', icon: 'edit', needs: () => true, run: async (d) => {
        const people = await api('GET', '/users');
        formDialog(`Edit ${d.name}`, [
          { name: 'name', label: 'Name', value: d.name, required: true },
          { name: 'size', label: 'Size shown to devices', type: 'size', value: d.size, required: true },
          { name: 'owner', label: 'Owner', type: 'select', value: d.owner_id, options: people.map((u) => [u.id, u.name]) },
          { name: 'access', label: 'Shared with', type: 'checks', value: d.access.map((a) => a.id), options: people.filter((u) => u.id !== d.owner_id).map((u) => [u.id, u.name]), hint: 'These people can read and change all files.' },
        ], 'Save', async (v) => { await api('PUT', `/disks/${d.id}`, v); toast('Disk changed'); t.reload(); });
      } },
      { text: 'Delete', icon: 'remove', needs: () => true, run: (d) => formDialog(`Delete ${d.name}`, [{ name: 'name', label: 'Type the name of the disk to confirm', required: true }], 'Delete for good', async (v) => {
        if (v.name !== d.name) throw new Error('The name does not match.');
        await api('DELETE', `/disks/${d.id}`); toast('Disk deleted'); t.reload();
      }, `All ${d.files.toLocaleString()} files of this disk and its trash are deleted. This cannot be undone.`) },
    ] : [],
  });
  main.append(t.node);
}

// Kinds of storage and the fields of their forms.
const KINDS = {
  local: { title: 'Folder on this server', fields: () => [{ name: 'path', label: 'Folder', required: true, placeholder: '/var/lib/dyskova/store', hint: 'The service must be allowed to write there.' }] },
  s3: { title: 'S3', external: true, fields: () => [
    { name: 'endpoint', label: 'Address', required: true, placeholder: 'https://s3.eu-central-1.amazonaws.com' },
    { name: 'region', label: 'Region', required: true, placeholder: 'eu-central-1' },
    { name: 'bucket', label: 'Bucket', required: true },
    { name: 'prefix', label: 'Folder in the bucket' },
    { name: 'access_key', label: 'Access key', required: true },
    { name: 'secret_key', label: 'Secret key', type: 'password', secret: true },
    { name: 'virtual_host', label: 'Bucket name is part of the host name', type: 'check' }] },
  webdav: { title: 'WebDAV', external: true, fields: () => [
    { name: 'endpoint', label: 'Address', required: true, placeholder: 'https://cloud.example.com/remote.php/dav/files/me' },
    { name: 'folder', label: 'Folder on the server' },
    { name: 'username', label: 'User name', required: true },
    { name: 'password', label: 'Password', type: 'password', secret: true, hint: 'Use an app password if the provider offers one.' }] },
  ftp: { title: 'FTP with TLS', external: true, fields: () => [
    { name: 'endpoint', label: 'Address', required: true, placeholder: 'ftps://ftp.example.com', hint: 'Add :990 if the server encrypts from the start.' },
    { name: 'folder', label: 'Folder on the server', placeholder: 'dyskova' },
    { name: 'username', label: 'User name', required: true },
    { name: 'password', label: 'Password', type: 'password', secret: true },
    { name: 'connections', label: 'Connections at the same time', type: 'number', min: 1, max: 16, value: 4, required: true, hint: 'Use fewer if the provider limits them. Each transfer opens a second one for its data.' }] },
  gdrive: { title: 'Google Drive', external: true, fields: () => [
    { name: 'folder', label: 'Folder in the drive', value: 'dyskova' },
    { name: 'client_id', label: 'Client ID', required: true, hint: 'From your own OAuth client in the Google Cloud console.' },
    { name: 'client_secret', label: 'Client secret', type: 'password', secret: true },
    { name: 'refresh_token', label: 'Refresh token', type: 'password', secret: true, hint: 'The README explains how to get one.' }] },
  crypt: { title: 'Encryption', layer: true, fields: (below) => [on('Encrypts', below)] },
  compress: { title: 'Compression', layer: true, fields: (below) => [on('Compresses', below), { name: 'level', label: 'Level', type: 'number', min: 1, max: 19, value: 3, hint: '1 is fast, 19 is small. Goes above encryption.' }] },
  chunker: { title: 'Split into parts', layer: true, fields: (below) => [on('Stores the parts in', below), { name: 'part_size', label: 'Largest part', type: 'size', value: 2 ** 20, hint: '64 KiB to 4 MiB. Goes above compression and encryption.' }] },
  union: { title: 'Union', layer: true, fields: (below) => [
    { name: 'storages', label: 'Storages', type: 'checks', options: below, value: [], required: true },
    { name: 'policy', label: 'New data goes to', type: 'select', options: POLICIES }] },
  combine: { title: 'Combined folders', layer: true, fields: (below) => [
    { name: 'folders', label: 'Folder for each storage', type: 'folders', options: below, value: {}, required: true, hint: 'Leave the folder empty to leave a storage out. Disks use one folder through an alias.' }] },
  alias: { title: 'Alias for a folder', layer: true, fields: (below) => [on('Storage', below), { name: 'path', label: 'Folder in it', required: true, placeholder: 'photos/disk' }] },
};
const POLICIES = [['mfs', 'The storage with the most free space'], ['ff', 'The first one with room, in the order of their names'], ['all', 'All of them, as a mirror']];
function on(label, below) { return { name: 'storage', label, type: 'select', options: below, required: true }; }

function storageFields(kind, stores, config) {
  const below = stores.map((x) => [x.name, x.name]);
  return KINDS[kind].fields(below).map((f) => ({ ...f, value: config ? config[f.name] : f.value,
    required: f.required || (f.secret && !config), hint: f.secret && config ? 'Leave empty to keep the current one.' : f.hint }));
}

// Data that is safe on this server but not at the provider yet.
function waiting(x) { return x.waiting.bytes ? `, ${bytes(x.waiting.bytes)} wait on this server` : ''; }

function describe(x) {
  const c = x.config;
  if (!c) return '–';
  return { local: () => c.path, s3: () => `${c.endpoint} / ${c.bucket}${c.prefix ? ` / ${c.prefix}` : ''}`, webdav: () => `${c.endpoint}${c.folder ? ` / ${c.folder}` : ''}`, ftp: () => `${c.endpoint}${c.folder ? ` / ${c.folder}` : ''}`, gdrive: () => `Google Drive / ${c.folder}`,
    crypt: () => `on ${c.storage}`, compress: () => `on ${c.storage}, level ${c.level}`, chunker: () => `on ${c.storage}, ${bytes(c.part_size)}`, alias: () => `${c.storage} / ${c.path}`,
    union: () => `${c.storages.join(' + ')} (${{ mfs: 'most free space', ff: 'first with room', all: 'mirror' }[c.policy]})`,
    combine: () => Object.entries(c.folders).map(([f, n]) => `${f} = ${n}`).join(', ') }[x.kind]();
}

async function storagesPage(main) {
  let all = [];
  const t = table({
    key: (x) => x.name, refresh: 10, empty: 'There is no storage yet. Add a folder on this server or a cloud provider.',
    load: async () => (all = await api('GET', '/storages')),
    columns: [
      { title: 'Name', value: (x) => x.name, show: (x) => x.name },
      { title: 'Kind', value: (x) => KINDS[x.kind].title, show: (x) => KINDS[x.kind].title },
      { title: 'Location', show: describe },
      { title: 'Free space', value: (x) => x.space?.free ?? -1, show: (x) => (x.space ? `${bytes(x.space.free)} of ${bytes(x.space.total)}` : '–') },
      { title: 'State', show: (x) => (x.error ? badge('bad', x.error + waiting(x)) : x.waiting.objects ? badge('ok', `Sending${waiting(x)}`) : x.for_disks ? badge('ok', 'Ready') : badge('warn', 'Needs encryption')) },
      { title: 'Disks', show: (x) => x.disks.join(', ') || '–' },
    ],
    tools: [
      { text: 'Add', icon: 'add', run: () => {
        const kinds = Object.entries(KINDS).filter(([, k]) => !k.layer || all.length);
        const box = formDialog('Add storage', [{ name: 'kind', label: 'Kind', type: 'select', options: kinds.map(([k, v]) => [k, v.title]) }], 'Next', async ({ kind }) => {
          box.addEventListener('close', () => addStorage(kind));
        });
        function addStorage(kind) {
          const fields = storageFields(kind, all, null);
          formDialog(`Add storage: ${KINDS[kind].title}`, [{ name: 'name', label: 'Name', required: true, hint: 'Letters, digits, - and _' }, ...fields,
            ...(KINDS[kind].external ? [{ name: 'encrypt', label: 'Add an encryption layer on top', type: 'check', value: true, hint: 'Disks can only use external storage through encryption.' }] : [])],
          'Add', async ({ name, encrypt, ...config }) => {
            await api('POST', '/storages', { name, config: { kind, ...config } });
            t.reload();
            if (encrypt) await api('POST', '/storages', { name: `${name}-crypt`, config: { kind: 'crypt', storage: name } });
            toast('Storage added'); t.reload();
          });
        }
      } },
      { text: 'Edit', icon: 'edit', needs: (x) => !!x.config, run: (x) => formDialog(`Edit ${x.name}`, storageFields(x.kind, all.filter((o) => o.name !== x.name), x.config), 'Save', async (v) => {
        await api('PUT', `/storages/${x.name}`, { kind: x.kind, ...v }); toast('Storage changed'); t.reload();
      }, x.disks.length ? 'Disks use this storage. Point it only at a place that holds the same data.' : null) },
      { text: 'Test', icon: 'test', needs: () => true, run: async (x) => {
        const r = await api('POST', `/storages/${x.name}/test`);
        dialog(`Test of ${x.name}`, r.error ? badge('bad', r.error) : badge('ok', `Writing, reading and deleting worked (${r.ms} ms).`));
      } },
      { text: 'Remove', icon: 'remove', needs: () => true, run: (x) => ask(`Remove ${x.name}`, 'The storage is removed from this list. Data in it is not deleted.', 'Remove', async () => {
        await api('DELETE', `/storages/${x.name}`); toast('Storage removed'); t.reload();
      }) },
    ],
  });
  main.append(t.node);
}

async function trashPage(main) {
  const mine = visit;
  const disks = await api('GET', '/disks');
  if (mine !== visit) return;
  if (!disks.length) { main.append(h('section', { className: 'panel' }, h('div', { className: 'empty' }, 'There is no virtual disk yet.'))); return; }
  const pick = h('select', { 'aria-label': 'Disk', onchange: () => t.reload() }, disks.map((d) => h('option', { value: d.id }, d.name)));
  const t = table({
    empty: 'The trash of this disk is empty.', extra: h('label', {}, 'Disk ', pick), load: () => api('GET', `/disks/${pick.value}/trash`),
    columns: [
      { title: 'File', value: (e) => e.path, show: (e) => e.path },
      { title: 'Size', right: true, value: (e) => e.size, show: (e) => bytes(e.size) },
      { title: 'Deleted', value: (e) => e.deleted_at, show: (e) => date(e.deleted_at) },
      { title: 'Removed for good', value: (e) => e.expires_at, show: (e) => date(e.expires_at) },
    ],
    tools: [
      { text: 'Restore', icon: 'restore', needs: () => true, run: async (e) => { await api('POST', `/disks/${pick.value}/trash/${e.id}`); toast('File restored'); t.reload(); } },
      { text: 'Delete', icon: 'remove', needs: () => true, run: (e) => ask('Delete for good', `${e.path} cannot be restored afterwards.`, 'Delete for good', async () => { await api('DELETE', `/disks/${pick.value}/trash/${e.id}`); t.reload(); }) },
      { text: 'Empty trash', icon: 'stop', run: () => ask('Empty trash', 'All files in the trash of this disk are deleted for good.', 'Empty trash', async () => { await api('DELETE', `/disks/${pick.value}/trash`); toast('Trash emptied'); t.reload(); }) },
    ],
  });
  main.append(t.node);
}

async function backupsPage(main) {
  const note = h('div');
  const t = table({
    empty: 'There is no backup yet.', key: (b) => `${b.storage}/${b.id}`,
    load: async () => {
      const b = await api('GET', '/backups');
      const failed = b.copies.filter((c) => c.error).map((c) => `${c.storage}: ${c.error}`);
      if (b.error) failed.unshift(b.error);
      note.replaceChildren(...(failed.length ? [h('div', { className: 'note error' }, icon('warn'), failed.join(' '))] : []),
        ...(b.enabled ? [] : [h('div', { className: 'note' }, icon('warn'), 'Automatic backups are off. Turn them on in the settings.')]));
      return b.copies.filter((c) => c.id);
    },
    columns: [
      { title: 'Made', value: (b) => -b.at, show: (b) => date(b.at) },
      { title: 'Storage', value: (b) => b.storage, show: (b) => b.storage },
      { title: 'Id', show: (b) => h('span', { className: 'mono' }, b.id) },
    ],
    tools: [{ text: 'Back up now', icon: 'add', run: async () => { toast('Backup started'); await api('POST', '/backups'); toast('Backup finished'); t.reload(); } }],
  });
  main.append(note, t.node, h('section', { className: 'panel' }, h('h2', {}, 'Restore'), h('div', { className: 'body' }, h('p', {}, 'Backups hold the encrypted metadata: names, folders, users and settings. To restore one onto a new server, run there:'),
    h('p', { className: 'mono' }, 'dyskova-server restore --storage storage.json'))));
}

/** Whether the panel was opened through a proxy such as a Cloudflare Tunnel, which passes nothing but HTTPS. */
const viaProxy = () => location.port === '';

async function proxmoxPage(main) {
  const note = h('div');
  const how = h('div', { className: 'body' });
  const line = (label, value, id) => h('tr', {}, h('th', { scope: 'row' }, label), h('td', { className: 'mono', id }, value));
  let p;
  const load = async () => {
    p = await api('GET', '/proxmox');
    note.replaceChildren(...(p.problem ? [h('div', { className: 'note error' }, icon('warn'), `Proxmox cannot connect: ${p.problem}`)] : []),
      ...(p.enabled ? [] : [h('div', { className: 'note' }, icon('warn'), isAdmin() ? 'The service for Proxmox is off. Turn it on in the settings.' : 'The service for Proxmox is off. Ask an administrator to turn it on.')]));
    const relay = p.web && viaProxy();
    how.replaceChildren(...(relay ? [h('p', {}, 'This address only passes HTTPS, so Proxmox needs a helper. Install the package dyskova-client on the Proxmox computer and run there as root:'),
      h('p', { className: 'mono', id: 'relay' }, `systemctl enable --now dyskova-proxmox@${location.hostname}`)] : []), h('p', {}, 'In Proxmox VE open Datacenter, Storage, Add, Proxmox Backup Server and enter:'), h('table', { className: 'facts' }, h('tbody', {},
      line('Server', relay ? '127.0.0.1:8007' : `${location.hostname}:${p.port}`), line('Username', p.tokens.length ? p.tokens.map((x) => x.login).join(' or ') : 'the name of a token, create one below'),
      line('Password', 'the secret of the token'), line('Datastore', p.datastores.map((d) => d.datastore).join(' or ') || 'create a virtual disk first'), line('Fingerprint', p.fingerprint, 'fingerprint'))));
    return p;
  };
  const backups = table({
    empty: 'There is no Proxmox backup yet.', load: async () => (await load()).backups, refresh: 15,
    columns: [
      { title: 'Made', value: (b) => -b['backup-time'], show: (b) => date(b['backup-time']) },
      { title: 'Machine', value: (b) => `${b['backup-type']}/${b['backup-id']}`, show: (b) => `${b['backup-type']}/${b['backup-id']}` },
      { title: 'Disk', value: (b) => b.disk, show: (b) => (b.ns ? `${b.disk}, ${b.ns}` : b.disk) },
      { title: 'Size', right: true, value: (b) => b.size, show: (b) => bytes(b.size) },
      { title: 'Notes', value: (b) => b.comment || '', show: (b) => b.comment || '–' },
      { title: 'State', show: (b) => [b.verification && b.verification.state !== 'ok' && badge('bad', 'Damaged'), b.protected ? badge('ok', 'Protected') : badge('off', 'Not protected')] },
    ],
    tools: [
      { text: 'Protect', icon: 'key', needs: (b) => !b.protected, run: async (b) => { await api('PUT', `/proxmox/backups/${b.id}`, { protected: true }); backups.reload(); } },
      { text: 'Unprotect', icon: 'off', needs: (b) => b.protected, run: async (b) => { await api('PUT', `/proxmox/backups/${b.id}`, { protected: false }); backups.reload(); } },
      { text: 'Delete', icon: 'remove', needs: (b) => !b.protected, run: (b) => ask('Delete backup', `The backup of ${b['backup-type']}/${b['backup-id']} from ${date(b['backup-time'])} is deleted. This cannot be undone.`, 'Delete for good', async () => { await api('DELETE', `/proxmox/backups/${b.id}`); toast('Backup deleted'); backups.reload(); }) },
    ],
  });
  const tokens = table({
    empty: 'There is no token yet. Proxmox needs one to sign in.', key: (x) => x.name, load: async () => (await load()).tokens,
    columns: [
      { title: 'Username in Proxmox', value: (x) => x.login, show: (x) => h('span', { className: 'mono' }, x.login) },
      { title: 'Created', value: (x) => x.created_at, show: (x) => date(x.created_at) },
      { title: 'Last used', value: (x) => -(x.last_used || 0), show: (x) => ago(x.last_used) },
      { title: 'Address', value: (x) => x.address || '', show: (x) => x.address || '–' },
    ],
    tools: [
      { text: 'Create token', icon: 'add', run: async () => {
        const people = isAdmin() ? await api('GET', '/users') : [];
        const fields = [{ name: 'name', label: 'Name', value: 'proxmox', required: true, hint: 'Letters, digits and . _ -' }];
        if (people.length > 1) fields.push({ name: 'user', label: 'Belongs to', type: 'select', value: me.session.id, options: people.map((u) => [u.id, u.name]), hint: 'Proxmox sees the virtual disks of this person.' });
        formDialog('Create token', fields, 'Create', async (v) => {
          const made = await api('POST', '/proxmox/tokens', v);
          tokens.reload();
          dialog('Token created', [h('p', {}, 'Username'), h('div', { className: 'secret mono', id: 'token-login' }, made.login), h('p', {}, 'Password'), h('div', { className: 'secret mono', id: 'token-secret' }, made.secret),
            h('p', { className: 'muted' }, 'The password is shown only now.')]);
        });
      } },
      { text: 'Delete token', icon: 'remove', needs: () => true, run: (x) => ask(`Delete ${x.login}`, 'Proxmox can no longer sign in with it. The backups stay.', 'Delete', async () => { await api('DELETE', `/proxmox/tokens/${encodeURIComponent(x.name)}`); toast('Token deleted'); tokens.reload(); }) },
    ],
  });
  main.append(note, backups.node, h('section', { className: 'panel' }, h('h2', {}, 'Connect Proxmox'), how), tokens.node);
}

/** A command with a button that copies it. */
function command(id, text) {
  const code = h('code', { className: 'mono', id }, text);
  return h('div', { className: 'command' }, code, h('button', { className: 'btn', type: 'button', onclick: async () => {
    try { await navigator.clipboard.writeText(text); toast('Copied'); } catch { getSelection().selectAllChildren(code); toast('Press Ctrl+C to copy'); }
  } }, 'Copy'));
}

function showLink(made) {
  const url = location.origin + made.path;
  // Behind a proxy the certificate is that of the proxy.
  const trust = made.pin && !viaProxy() ? `-k --pinnedpubkey "${made.pin}" ` : '';
  dialog('Upload link', [h('p', {}, 'Open this link in a browser on the other computer, or use a command below. The link is shown only now.'),
    command('upload-url', url),
    h('p', {}, 'Send a file from Linux or macOS'), command('upload-file', `curl ${trust}-T FILE "${url}"`),
    h('p', {}, 'Send a folder from Linux or macOS'), command('upload-folder', `tar cf - FOLDER | curl ${trust}-T - "${url}"`),
    h('p', {}, 'Send a file from Windows 11'), command('upload-file-win', `curl.exe ${trust}-T "FILE" "${url}"`),
    h('p', {}, 'Send a folder from Windows 11'), command('upload-folder-win', `cmd /c 'tar -cf - "FOLDER" | curl.exe ${trust}-T - "${url}"'`),
    h('p', { className: 'muted' }, 'Replace FILE and FOLDER with a name or path. ',
      viaProxy() ? 'Cloudflare refuses more than 100 MB in one command on most plans. The page in the browser has no such limit.' : 'With Windows 10 use the browser.')], true);
}

const VALID = [[3600, '1 hour'], [86400, '1 day'], [7 * 86400, '7 days'], [30 * 86400, '30 days']];

async function uploadsPage(main) {
  const t = table({
    empty: 'There is no upload link yet. With one, a computer without Dyskova can send files to a disk.', load: () => api('GET', '/uploads'), refresh: 10,
    columns: [
      { title: 'Created', value: (l) => -l.created_at, show: (l) => date(l.created_at) },
      { title: 'State', value: (l) => l.state, show: (l) => (l.state === 'open' ? badge('ok', 'Open') : badge('off', l.state === 'used' ? 'Used' : 'Expired')) },
      { title: 'Note', value: (l) => l.name, show: (l) => l.name || '–' },
      { title: 'Goes to', value: (l) => l.disk, show: (l) => `${l.disk}: /${l.folder}` },
      { title: 'Works', value: (l) => l.expires_at, show: (l) => `${l.once ? 'once, ' : ''}until ${date(l.expires_at)}` },
      { title: 'Files', right: true, value: (l) => l.files, show: (l) => l.files.toLocaleString() },
      { title: 'Received', right: true, value: (l) => l.bytes, show: (l) => bytes(l.bytes) },
      ...(isAdmin() ? [{ title: 'User', value: (l) => l.user, show: (l) => l.user }] : []),
    ],
    tools: [
      { text: 'Create link', icon: 'add', run: async () => {
        const disks = await api('GET', '/disks');
        if (!disks.length) { toast('Create a virtual disk first'); return; }
        formDialog('Create upload link', [
          { name: 'disk', label: 'Virtual disk', type: 'select', options: disks.map((d) => [d.id, d.name]) },
          { name: 'folder', label: 'Folder', value: 'Received', hint: 'It is created when something arrives. Leave it empty for the top of the disk.' },
          { name: 'valid_secs', label: 'Works for', type: 'select', value: 86400, options: VALID },
          { name: 'once', label: 'Close after the first transfer', type: 'check', value: true, hint: 'One file or folder with a command, or everything chosen at once in the browser.' },
          { name: 'name', label: 'Note', hint: 'Optional. The sender sees it too.' },
        ], 'Create', async (v) => { const made = await api('POST', '/uploads', { ...v, valid_secs: Number(v.valid_secs) }); t.reload(); showLink(made); },
        'Whoever has the link can add files to this folder, but cannot see or change anything on the disk.');
      } },
      { text: 'Delete', icon: 'remove', needs: () => true, run: (l) => ask('Delete upload link', 'The link stops working at once. Files that arrived stay on the disk.', 'Delete', async () => { await api('DELETE', `/uploads/${l.id}`); toast('Link deleted'); t.reload(); }) },
    ],
  });
  main.append(t.node);
}

async function devicesPage(main) {
  const t = table({
    empty: 'No device is paired yet.', load: () => api('GET', '/devices'), refresh: 10,
    columns: [
      { title: 'Name', value: (d) => d.name, show: (d) => d.name },
      { title: 'State', value: (d) => (d.revoked ? 2 : d.online ? 0 : 1), show: (d) => (d.revoked ? badge('bad', 'Revoked') : d.online ? badge('ok', 'Online') : badge('off', 'Offline')) },
      { title: 'User', value: (d) => d.user, show: (d) => d.user },
      { title: 'System', value: (d) => d.platform, show: (d) => d.platform },
      { title: 'Address', value: (d) => d.address || '', show: (d) => d.address || '–' },
      { title: 'Last seen', value: (d) => -(d.last_seen || 0), show: (d) => ago(d.last_seen) },
      { title: 'Paired', value: (d) => d.created_at, show: (d) => date(d.created_at) },
    ],
    tools: [
      { text: 'Pair device', icon: 'add', run: async () => {
        const people = isAdmin() ? await api('GET', '/users') : [];
        const show = async (user) => {
          const p = await api('POST', '/pairing', { user });
          dialog('Pair a device', [h('p', {}, 'Run this on the device, then enter the code:'),
            h('p', { className: 'mono' }, `dyskova pair ${p.web && viaProxy() ? location.origin : `${location.hostname}:${p.port}`}`),
            h('div', { className: 'secret mono', id: 'pair-code' }, p.code),
            h('p', { className: 'muted' }, `The code works once and is valid for ${Math.round(p.valid_secs / 60)} minutes.`)]);
        };
        if (people.length < 2) await show(me.session.id);
        else formDialog('Pair a device', [{ name: 'user', label: 'Belongs to', type: 'select', value: me.session.id, options: people.map((u) => [u.id, u.name]) }], 'Show code', (v) => show(v.user));
      } },
      { text: 'Rename', icon: 'edit', needs: () => true, run: (d) => formDialog(`Rename ${d.name}`, [{ name: 'name', label: 'Name', value: d.name, required: true, hint: 'The device uses its new name for conflict copies after pairing again.' }], 'Save', async (v) => { await api('PUT', `/devices/${d.id}`, v); t.reload(); }) },
      { text: 'Revoke', icon: 'stop', needs: (d) => !d.revoked, run: (d) => ask(`Revoke ${d.name}`, 'The device loses access immediately. Changes it has not uploaded yet stay on the device.', 'Revoke', async () => { await api('PUT', `/devices/${d.id}`, { revoke: true }); toast('Device revoked'); t.reload(); }) },
      { text: 'Remove', icon: 'remove', needs: (d) => d.revoked, run: (d) => ask(`Remove ${d.name}`, 'The entry disappears from this list.', 'Remove', async () => { await api('DELETE', `/devices/${d.id}`); t.reload(); }) },
    ],
  });
  main.append(t.node);
}

const ROLES = [['user', 'User'], ['admin', 'Administrator']];

async function usersPage(main) {
  const t = table({
    empty: 'There are no users.', load: () => api('GET', '/users'),
    columns: [
      { title: 'Name', value: (u) => u.name, show: (u) => u.name },
      { title: 'Role', value: (u) => u.role, show: (u) => ROLES.find((r) => r[0] === u.role)[1] },
      { title: 'State', value: (u) => Number(u.disabled), show: (u) => (u.disabled ? badge('off', 'Disabled') : badge('ok', 'Active')) },
      { title: 'Second factor', value: (u) => Number(!u.totp), show: (u) => (u.totp ? badge('ok', 'On') : badge('off', 'Off')) },
      { title: 'Devices', right: true, value: (u) => u.devices, show: (u) => u.devices },
      { title: 'Disks', right: true, value: (u) => u.disks, show: (u) => u.disks },
      { title: 'Created', value: (u) => u.created_at, show: (u) => date(u.created_at) },
    ],
    tools: [
      { text: 'Create', icon: 'add', run: () => formDialog('Create user', [
        { name: 'name', label: 'Name', required: true },
        { name: 'password', label: 'Password', type: 'password', autocomplete: 'new-password', required: true, hint: 'At least 10 characters.' },
        { name: 'role', label: 'Role', type: 'select', options: ROLES, hint: 'Users see only their own disks and devices.' },
      ], 'Create', async (v) => { await api('POST', '/users', v); toast('User created'); t.reload(); }) },
      { text: 'Edit', icon: 'edit', needs: () => true, run: (u) => formDialog(`Edit ${u.name}`, [
        { name: 'role', label: 'Role', type: 'select', value: u.role, options: ROLES },
        { name: 'password', label: 'New password', type: 'password', autocomplete: 'new-password', hint: 'Leave empty to keep the current one.' },
        { name: 'disabled', label: 'Disabled', type: 'check', value: u.disabled, hint: 'The person cannot sign in, and their devices lose access.' },
        ...(u.totp ? [{ name: 'reset_totp', label: 'Turn off the second factor', type: 'check' }] : []),
      ], 'Save', async (v) => { await api('PUT', `/users/${u.id}`, v); toast('User changed'); if (u.id === me.session.id) start(); else t.reload(); }) },
      { text: 'Delete', icon: 'remove', needs: () => true, run: (u) => ask(`Delete ${u.name}`, 'The user and their devices are removed.', 'Delete', async () => { await api('DELETE', `/users/${u.id}`); toast('User deleted'); t.reload(); }) },
    ],
  });
  main.append(t.node);
}

async function logsPage(main) {
  let list = [];
  let wait;
  const level = h('select', { 'aria-label': 'Level', onchange: () => t.reload() }, [['info', 'All messages'], ['warning', 'Warnings and errors'], ['error', 'Errors']].map(([v, l]) => h('option', { value: v }, l)));
  const search = h('input', { type: 'search', placeholder: 'Search', 'aria-label': 'Search', oninput: () => { clearTimeout(wait); wait = setTimeout(() => t.reload(), 300); } });
  const fetchPage = (before) => api('GET', `/logs?${new URLSearchParams({ level: level.value, search: search.value, ...(before ? { before } : {}) })}`);
  const more = h('button', { className: 'btn', type: 'button', onclick: async () => { older = true; await t.reload(); } }, 'Older messages');
  let older = false;
  const t = table({
    empty: 'No messages match.', extra: [level, search], foot: more,
    load: async () => {
      const page = await fetchPage(older && list.length ? list[list.length - 1].id : null);
      list = older ? [...list, ...page.entries] : page.entries;
      older = false;
      more.disabled = page.entries.length < page.page;
      return list;
    },
    columns: [
      { title: 'Time', value: (e) => -e.id, show: (e) => h('span', { className: 'num' }, new Date(e.at_ms).toLocaleString()) },
      { title: 'Level', show: (e) => badge({ error: 'bad', warning: 'warn', info: 'off' }[e.level], e.level[0].toUpperCase() + e.level.slice(1)) },
      { title: 'Source', value: (e) => e.target, show: (e) => (e.target === 'audit' ? 'Panel' : e.target.replace(/^dyskova_server(::)?/, '') || 'server') },
      { title: 'Message', show: (e) => e.message },
    ],
  });
  main.append(t.node);
}

const SUITES = [['TLS_AES_256_GCM_SHA384', 'AES-256-GCM'], ['TLS_CHACHA20_POLY1305_SHA256', 'ChaCha20-Poly1305'], ['TLS_AES_128_GCM_SHA256', 'AES-128-GCM']];

async function settingsPage(main) {
  const mine = visit;
  const [v, k] = await Promise.all([api('GET', '/settings'), api('GET', '/keys')]);
  if (mine !== visit) return;
  const groups = [
    ['Transfer', [
      { name: 'quic', label: 'QUIC (UDP)', type: 'check', value: v.quic },
      { name: 'tcp', label: 'TCP with TLS 1.3', type: 'check', value: v.tcp },
      { name: 'web', label: 'Through the web port (HTTPS)', type: 'check', value: v.web, hint: 'For servers without a public address, behind a Cloudflare Tunnel or another proxy.' },
      { name: 'cipher_suites', label: 'Cipher suites', type: 'checks', options: SUITES, value: v.cipher_suites },
      { name: 'preferred', label: 'Preferred cipher suite', type: 'select', options: SUITES, value: v.cipher_suites[0] },
      { name: 'upload_limit', label: 'Limit for uploads from devices', type: 'size', per: '/s', zero: true, value: v.upload_limit, hint: '0 means no limit.' },
      { name: 'download_limit', label: 'Limit for downloads to devices', type: 'size', per: '/s', zero: true, value: v.download_limit, hint: '0 means no limit.' }]],
    ['Data', [
      { name: 'upload_cache', label: 'Upload cache on this server', type: 'size', zero: true, value: v.upload_cache, hint: 'Uploads are kept here first and then go to the provider in the background. 0 sends them directly.' },
      { name: 'encryption', label: 'Encryption of new data', type: 'select', value: v.encryption, options: [['xchacha20-poly1305', 'XChaCha20-Poly1305'], ['aes-256-gcm', 'AES-256-GCM']], hint: 'Existing data stays readable.' },
      { name: 'trash_days', label: 'Days in the trash', type: 'number', min: 1, max: 3650, value: v.trash_days },
      { name: 'gc_grace_hours', label: 'Hours before unused data is deleted', type: 'number', min: 0, value: v.gc_grace_secs / 3600 }]],
    ['Metadata backup', [
      { name: 'backup', label: 'Back up automatically', type: 'check', value: v.backup, hint: 'An encrypted copy goes to every storage a disk uses.' },
      { name: 'backup_minutes', label: 'Minutes between backups', type: 'number', min: 1, max: 1440, value: v.backup_interval_secs / 60, hint: 'Only made when something changed.' },
      { name: 'backup_keep', label: 'Copies to keep', type: 'number', min: 2, max: 1000, value: v.backup_keep }]],
    ['Proxmox', [
      { name: 'pbs', label: 'Accept backups from Proxmox', type: 'check', value: v.pbs, hint: 'Works like a Proxmox Backup Server. Every virtual disk is a datastore.' },
      { name: 'pbs_port', label: 'Port (TCP)', type: 'number', min: 1024, max: 65535, value: v.pbs_port, hint: 'Proxmox uses 8007 unless told otherwise.' }]],
  ];
  const fields = groups.flatMap((g) => g[1]);
  const form = buildForm(fields, 'Save settings', async (n) => {
    const suites = n.cipher_suites.sort((a, b) => (b === n.preferred) - (a === n.preferred));
    const next = { ...v, ...n, cipher_suites: suites, gc_grace_secs: Math.round(n.gc_grace_hours * 3600), backup_interval_secs: Math.round(n.backup_minutes * 60) };
    for (const extra of ['preferred', 'gc_grace_hours', 'backup_minutes']) delete next[extra];
    await api('PUT', '/settings', next);
    toast('Settings saved');
  });
  // Sort the finished fields into groups.
  const rows = [...form.children];
  const box = h('div', { className: 'settings' });
  let at = 0;
  for (const [title, list] of groups) { box.append(h('fieldset', {}, h('legend', {}, title), rows.slice(at, at + list.length))); at += list.length; }
  form.prepend(box);
  const secretFields = [
    { name: 'recovery', label: 'Use the recovery key', type: 'check' },
    { name: 'secret', label: 'Current encryption password or recovery key', type: 'password', required: true }];
  const keyPanel = h('section', { className: 'panel' }, h('h2', {}, 'Encryption key'), h('div', { className: 'body' }, k.id ? [
    h('p', {}, k.auto_unlock ? 'The server unlocks the key itself when it starts.' : 'After every start an administrator must enter the encryption password.'),
    h('p', { className: 'muted mono' }, k.id), h('br'),
    h('button', { className: 'btn', type: 'button', onclick: () => formDialog('Change encryption password', [...secretFields, { name: 'new_password', label: 'New encryption password', type: 'password', autocomplete: 'new-password', required: true, hint: 'At least 12 characters. The recovery key stays valid.' }], 'Change', async (x) => { await api('PUT', '/keys', x); toast('Encryption password changed'); }) }, icon('key'), 'Change password'), ' ',
    h('button', { className: 'btn', type: 'button', onclick: () => formDialog(k.auto_unlock ? 'Turn off automatic unlock' : 'Turn on automatic unlock', secretFields, k.auto_unlock ? 'Turn off' : 'Turn on', async (x) => { await api('PUT', '/keys', { ...x, auto_unlock: !k.auto_unlock }); toast('Saved'); go(); }, k.auto_unlock ? 'After the next start the disks stay offline until an administrator enters the encryption password.' : 'The key is stored in a file on this server that only the service can read.') }, k.auto_unlock ? 'Turn off automatic unlock' : 'Turn on automatic unlock'),
  ] : h('p', {}, 'No encryption key yet. Create one on the server with: dyskova-server keys init')));
  main.append(h('section', { className: 'panel' }, h('div', { className: 'body' }, form)), keyPanel);
}

async function accountPage(main) {
  const u = me.session;
  const password = buildForm([
    { name: 'current', label: 'Current password', type: 'password', autocomplete: 'current-password', required: true },
    { name: 'new', label: 'New password', type: 'password', autocomplete: 'new-password', required: true, hint: 'At least 10 characters.' },
    { name: 'again', label: 'Repeat the new password', type: 'password', autocomplete: 'new-password', required: true },
  ], 'Change password', async (v) => {
    if (v.new !== v.again) throw new Error('The new passwords do not match.');
    await api('POST', '/account/password', { current: v.current, new: v.new });
    password.reset(); toast('Password changed. Other sessions were signed out.');
  });
  const ownPassword = [{ name: 'password', label: 'Your password', type: 'password', autocomplete: 'current-password', required: true }];
  const turnOn = () => {
    let next;
    const box = formDialog('Turn on the second factor', ownPassword, 'Next', async (v) => { next = await api('POST', '/account/totp', v); });
    box.addEventListener('close', () => {
      if (!next) return;
      const n = next.qr_size;
      const path = next.qr.map((on, i) => (on ? `M${i % n} ${Math.floor(i / n)}h1v1h-1z` : '')).join('');
      const qr = s('svg', { class: 'qr', viewBox: `0 0 ${n} ${n}`, 'shape-rendering': 'crispEdges', role: 'img', 'aria-label': 'QR code for your authenticator app' }, s('path', { d: path, fill: '#000' }));
      let second;
      second = dialog('Turn on the second factor', [h('p', {}, 'Scan this code with an authenticator app, or type in the key.'), qr,
        h('div', { className: 'secret mono', id: 'totp-secret' }, next.secret),
        buildForm([{ name: 'code', label: 'Code from the app', autocomplete: 'one-time-code', required: true }], 'Turn on', async (v) => { await api('PUT', '/account/totp', v); second.close(); toast('Second factor turned on'); start(); })]);
    });
  };
  const turnOff = () => formDialog('Turn off the second factor', ownPassword, 'Turn off', async (v) => { await api('POST', '/account/totp/disable', v); toast('Second factor turned off'); start(); });
  main.append(
    h('section', { className: 'panel' }, h('h2', {}, `${u.name}, ${ROLES.find((r) => r[0] === u.role)[1].toLowerCase()}`), h('div', { className: 'body' }, password)),
    h('section', { className: 'panel' }, h('h2', {}, 'Second factor'), h('div', { className: 'body' }, h('p', {}, u.totp ? badge('ok', 'Signing in needs a code from your authenticator app.') : 'Protect your account with a code from an authenticator app.'), h('br'),
      h('button', { className: 'btn', type: 'button', onclick: u.totp ? turnOff : turnOn }, icon('key'), u.totp ? 'Turn off' : 'Turn on'))));
}

// ----- frame -----------------------------------------------------------------

const allowed = (p) => !p.admin || isAdmin();
const pageName = () => { const n = location.hash.slice(1); return PAGES[n] && allowed(PAGES[n]) ? n : 'dashboard'; };

function frame() {
  const items = [];
  const groups = {};
  for (const [name, p] of Object.entries(PAGES)) {
    if (!allowed(p)) continue;
    const link = h('li', {}, h('a', { href: `#${name}`, 'data-page': name }, p.icon && icon(p.icon), p.title));
    if (!p.group) { items.push(link); continue; }
    if (!groups[p.group]) {
      const list = groups[p.group] = h('ul');
      const head = h('button', { type: 'button', 'aria-expanded': 'true', onclick: () => head.setAttribute('aria-expanded', String(head.getAttribute('aria-expanded') !== 'true')) }, icon(GROUP_ICONS[p.group]), p.group);
      const arrow = icon('arrow'); arrow.classList.add('arrow'); head.append(arrow);
      items.push(h('li', {}, head, list));
    }
    groups[p.group].append(link);
  }
  const root = h('div', { className: 'frame' },
    h('header', { className: 'topbar' }, h('button', { id: 'menu-button', type: 'button', 'aria-label': 'Menu', onclick: () => root.classList.toggle('menu') }, icon('menu')),
      h('span', { className: 'brand' }, h('img', { src: '/logo.svg', alt: '' }), 'Dyskova'), me.server_name !== 'Dyskova' && h('span', { className: 'place' }, me.server_name),
      h('span', { className: 'space' }),
      h('button', { type: 'button', onclick: () => { location.hash = 'account'; } }, icon('account'), me.session.name),
      h('button', { type: 'button', id: 'sign-out', 'aria-label': 'Sign out', onclick: async () => { try { await api('POST', '/logout'); } catch { /* already signed out */ } me = null; history.replaceState(null, '', '/'); start(); } }, icon('exit'), h('span', { className: 'word' }, 'Sign out'))),
    h('nav', { className: 'sidebar', 'aria-label': 'Pages' }, h('ul', {}, items)),
    h('main'));
  app.replaceChildren(root);
}

async function go() {
  if (!me || !me.session) return;
  clearInterval(timer);
  visit++;
  const mine = visit;
  const name = pageName();
  const page = PAGES[name];
  const root = app.querySelector('.frame');
  root.classList.remove('menu');
  for (const a of root.querySelectorAll('nav a')) a.dataset.page === name ? a.setAttribute('aria-current', 'page') : a.removeAttribute('aria-current');
  document.title = `${page.title} – Dyskova`;
  const main = h('main', {}, h('div', { className: 'crumbs' }, page.group && [page.group, ' / '], h('b', {}, page.title)));
  root.querySelector('main').replaceWith(main);
  if (me.locked && isAdmin()) main.append(h('div', { className: 'note' }, icon('key'), 'The encryption key is locked, so encrypted disks are offline.',
    h('button', { className: 'btn', type: 'button', onclick: () => formDialog('Unlock', [{ name: 'recovery', label: 'Use the recovery key', type: 'check' }, { name: 'secret', label: 'Encryption password or recovery key', type: 'password', required: true }], 'Unlock', async (v) => { await api('POST', '/unlock', v); toast('Unlocked'); start(); }) }, 'Unlock')));
  try { await page.draw(main); } catch (e) { if (mine === visit) main.append(h('div', { className: 'note error' }, icon('warn'), e.message)); }
}

function gate(title, content) {
  app.replaceChildren(h('div', { className: 'gate' }, h('div', { className: 'panel' }, h('div', { className: 'title' }, h('img', { src: '/logo.svg', alt: '' }), h('h1', {}, title)), content)));
  app.querySelector('input')?.focus();
}

function loginPage() {
  const form = (needCode, values = {}) => buildForm([
    { name: 'name', label: 'Name', autocomplete: 'username', required: true, value: values.name },
    { name: 'password', label: 'Password', type: 'password', autocomplete: 'current-password', required: true, value: values.password },
    ...(needCode ? [{ name: 'code', label: 'Code from your authenticator app', autocomplete: 'one-time-code', required: true }] : []),
  ], 'Sign in', async (v) => {
    const r = await api('POST', '/login', v);
    if (r.need_code) { gate('Sign in', form(true, v)); app.querySelector('[name=code]').focus(); } else start();
  });
  gate(me.server_name === 'Dyskova' ? 'Sign in to Dyskova' : `Sign in to ${me.server_name}`, form(false));
}

function setupPage() {
  const keys = me.setup_keys;
  gate('Set up Dyskova', [h('p', {}, 'Get the setup code on the server with ', h('span', { className: 'mono' }, 'dyskova-server setup-code')), buildForm([
    { name: 'code', label: 'Setup code', required: true },
    { name: 'name', label: 'Name of the administrator', autocomplete: 'username', required: true },
    { name: 'password', label: 'Password', type: 'password', autocomplete: 'new-password', required: true, hint: 'For signing in. At least 10 characters.' },
    ...(keys ? [
      { name: 'encryption_password', label: 'Encryption password', type: 'password', autocomplete: 'new-password', required: true, hint: 'Protects the key for all cloud data. At least 12 characters, different from the password above.' },
      { name: 'manual_unlock', label: 'Ask for it after every start', type: 'check', hint: 'Safer if the server is stolen, but disks stay offline until you enter it.' }] : []),
  ], 'Continue', async (v) => {
    const r = await api('POST', '/setup/start', { encryption_password: '', manual_unlock: false, ...v });
    if (!r.recovery_key) { await api('POST', '/setup/finish', { code: v.code }); start(); return; }
    gate('Save the recovery key', [
      h('p', {}, 'This key is the only way to your data if you forget the encryption password. It is shown only now. Write it down and keep it away from this server.'),
      h('div', { className: 'secret mono', id: 'recovery-key' }, r.recovery_key),
      buildForm([{ name: 'recovery_key', label: 'Type the recovery key to confirm', required: true }], 'Finish setup', async (x) => { await api('POST', '/setup/finish', { code: v.code, ...x }); start(); })]);
  })]);
}

async function start() {
  clearInterval(timer);
  visit++;
  for (const d of document.querySelectorAll('dialog')) d.remove();
  try { me = await api('GET', '/state'); } catch (e) {
    gate('Dyskova', [h('p', {}, e.message), h('button', { className: 'btn primary', type: 'button', onclick: start }, 'Try again')]);
    return;
  }
  if (me.setup) setupPage(); else if (!me.session) loginPage(); else { frame(); go(); }
}

window.addEventListener('hashchange', go);
start();
