'use strict';
// Page of an upload link. Files are sent in pieces, so an interruption costs only one piece
// and proxies that limit the size of a request do not matter.

const box = document.getElementById('send');
const base = `/api/up/${location.pathname.split('/')[2]}`;
const queue = [];
let link = null;
let running = false;
let left = 0;     // bytes that are not sent yet
let failed = 0;

function h(tag, attrs, ...children) {
  const node = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs || {})) {
    if (k.startsWith('on')) node.addEventListener(k.slice(2), v);
    else if (k in node) node[k] = v;
    else node.setAttribute(k, v);
  }
  node.append(...children.flat().filter((c) => c != null && c !== false));
  return node;
}

function bytes(n) {
  const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB'];
  let i = 0;
  while (n >= 1024 && i < units.length - 1) { n /= 1024; i++; }
  return `${i && n < 100 ? n.toFixed(1) : Math.round(n)} ${units[i]}`;
}

class Refused extends Error {}

/** One request. A refusal by the server is final; anything else can be tried again. */
function request(method, path, body, progress) {
  return new Promise((resolve, reject) => {
    const x = new XMLHttpRequest();
    x.open(method, base + path);
    x.responseType = 'json';
    if (body && !(body instanceof Blob)) { x.setRequestHeader('content-type', 'application/json'); body = JSON.stringify(body); }
    if (progress) x.upload.onprogress = (e) => progress(e.loaded);
    x.onload = () => {
      if (x.status < 300) { resolve(x.response); return; }
      const text = (x.response && x.response.error) || `the server answered with error ${x.status}`;
      reject(x.status === 429 || x.status === 503 || x.status === 502 || x.status === 504 || x.status >= 520
        ? new Error(text) : new Refused(text));
    };
    x.onerror = () => reject(new Error('the server cannot be reached'));
    x.send(body || null);
  });
}

const wait = (ms) => new Promise((done) => { setTimeout(done, ms); });

async function persist(item, run) {
  for (let pause = 1; ; pause = Math.min(pause * 2, 30)) {
    try { return await run(); } catch (e) {
      if (e instanceof Refused) throw e;
      // A file that was changed or removed looks like a broken connection.
      try { await item.file.slice(0, 1).arrayBuffer(); } catch { throw new Refused('the file can no longer be read'); }
      show(item, `Trying again: ${e.message}`);
      await wait(pause * 1000);
    }
  }
}

function show(item, text, kind) {
  item.state.textContent = text;
  item.state.className = kind || 'muted';
}

function progress(item, sent) {
  left -= sent - item.sent;
  item.sent = sent;
  item.fill.style.width = `${item.file.size ? (sent / item.file.size) * 100 : 100}%`;
  show(item, `${bytes(sent)} of ${bytes(item.file.size)}`);
  summary.textContent = `${bytes(left)} left. Keep this page open.`;
}

async function send(item) {
  const { file } = item;
  const started = await persist(item, () => request('POST', '/files', { path: item.path, size: file.size, mtime: file.lastModified }));
  let at = started.next * link.chunk;
  progress(item, Math.min(at, file.size));
  while (at < file.size) {
    const piece = file.slice(at, at + link.piece);
    const from = at;
    await persist(item, () => request('PUT', `/files/${started.file}/${from / link.chunk}`, piece, (n) => progress(item, Math.min(from + n, file.size))));
    at += piece.size;
    progress(item, at);
  }
  const { name } = await persist(item, () => request('POST', `/files/${started.file}`));
  const own = item.path.split('/').pop();
  show(item, name === own ? 'Sent' : `Sent as ${name}`, 'good');
}

async function run() {
  if (running) return;
  running = true;
  pick.classList.toggle('busy', true);
  while (queue.length) {
    const item = queue.shift();
    try { await send(item); } catch (e) {
      failed++;
      left -= item.file.size - item.sent;
      show(item, `Not sent: ${e.message}`, 'bad');
    }
  }
  running = false;
  pick.classList.toggle('busy', false);
  if (failed) { summary.textContent = 'Not everything was sent. Choose the files again to try once more.'; failed = 0; return; }
  if (link.once) {
    try { await request('POST', ''); } catch { /* it expires anyway */ }
    pick.remove();
    summary.textContent = 'Everything was sent. This link is now closed.';
  } else summary.textContent = 'Everything was sent.';
}

function add(files) {
  for (const { file, path } of files) {
    const fill = h('i');
    const state = h('span', { className: 'muted' }, 'Waiting');
    list.append(h('li', {}, h('div', {}, h('span', { className: 'path' }, path), state), h('div', { className: 'meter' }, fill)));
    queue.push({ file, path, fill, state, sent: 0 });
    left += file.size;
  }
  if (queue.length) run();
}

/** Files of a dropped folder, with their paths. */
async function walk(entry, out) {
  if (entry.isFile) {
    const file = await new Promise((ok, no) => { entry.file(ok, no); });
    out.push({ file, path: entry.fullPath.replace(/^\//, '') });
    return;
  }
  const reader = entry.createReader();
  for (;;) {
    // A call returns only some of the entries.
    const some = await new Promise((ok, no) => { reader.readEntries(ok, no); });
    if (!some.length) return;
    for (const e of some) await walk(e, out);
  }
}

function chooser(text, folder) {
  const input = h('input', { type: 'file', multiple: true, className: 'hidden', name: folder ? 'folder' : 'files', onchange: () => {
    add([...input.files].map((file) => ({ file, path: file.webkitRelativePath || file.name })));
    input.value = '';
  } });
  if (folder) input.webkitdirectory = true;
  return [input, h('button', { className: folder ? 'btn' : 'btn primary', type: 'button', onclick: () => input.click() }, text)];
}

const list = h('ul', { className: 'files' });
const summary = h('p', { role: 'status' });
const pick = h('div', { className: 'drop' }, h('p', {}, 'Drop files or folders here'), h('div', { className: 'actions' }, chooser('Choose files'), chooser('Choose a folder', true)));

document.addEventListener('dragover', (e) => { e.preventDefault(); pick.classList.add('over'); });
document.addEventListener('dragleave', (e) => { if (!e.relatedTarget) pick.classList.remove('over'); });
document.addEventListener('drop', async (e) => {
  e.preventDefault();
  pick.classList.remove('over');
  if (!link || !pick.isConnected) return;
  const entries = [...e.dataTransfer.items].map((i) => i.webkitGetAsEntry()).filter(Boolean);
  const out = [];
  try { for (const entry of entries) await walk(entry, out); add(out); } catch { summary.textContent = 'A dropped folder could not be read.'; }
});
window.addEventListener('beforeunload', (e) => { if (running) e.preventDefault(); });

(async () => {
  try { link = await request('GET', ''); } catch (e) {
    box.append(h('p', { className: 'form-error' }, `${e.message[0].toUpperCase()}${e.message.slice(1)}.`));
    return;
  }
  const until = new Date(link.expires_at * 1000).toLocaleString([], { dateStyle: 'medium', timeStyle: 'short' });
  box.append(h('p', {}, `To ${link.server}${link.name ? `, ${link.name}` : ''}. The link works until ${until}${link.once ? ' and for one transfer, so choose everything at once' : ''}.`), pick, list, summary);
})();
