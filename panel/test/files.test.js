import test from 'node:test';
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import { WebSocket } from 'ws';
import { openDb } from '../src/db.js';
import { createUser } from '../src/auth.js';
import { createPanel } from '../src/server.js';
import { createEnrolmentToken, exchangeEnrolmentToken } from '../src/tokens.js';
import { encodeFileFrame, FILE_RANGE_CHUNK, FILE_CHUNK_SIZE } from '../src/files.js';

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

async function login(base) {
  const res = await fetch(`${base}/login`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ username: 'kabir', password: 'hunter2' }),
  });
  assert.equal(res.status, 200);
  return res.headers.get('set-cookie').split(';')[0];
}

function openWs(url, headers) {
  return new Promise((resolve, reject) => {
    const ws = new WebSocket(url, { headers });
    ws.once('open', () => resolve(ws));
    ws.once('error', reject);
    ws.once('unexpected-response', (_req, res) =>
      reject(new Error(`upgrade failed: ${res.statusCode}`))
    );
  });
}

// Deterministic test data set served by the scripted fake node.
const DATA = Buffer.alloc(700_000);
for (let i = 0; i < DATA.length; i++) DATA[i] = i % 251;
const DATA_SHA = crypto.createHash('sha256').update(DATA).digest('hex');

const ZIP = Buffer.concat([Buffer.from([0x50, 0x4b, 0x03, 0x04]), Buffer.alloc(600_000, 0x5a)]);
const ZIP_SHA = crypto.createHash('sha256').update(ZIP).digest('hex');

function attachFakeNode(ws, state) {
  ws.on('message', (data, isBinary) => {
    if (isBinary) return;
    const msg = JSON.parse(data.toString('utf8'));
    state.messages.push(msg);
    const reply = (obj) => ws.send(JSON.stringify(obj));
    switch (msg.type) {
      case 'file_list':
        if (msg.path.includes('denied')) {
          reply({
            type: 'file_error',
            request_id: msg.request_id,
            path: msg.path,
            code: 'permission_denied',
            message: `permission denied: ${msg.path}`,
          });
        } else if (msg.path.includes('..')) {
          reply({
            type: 'file_error',
            request_id: msg.request_id,
            path: msg.path,
            code: 'path_traversal',
            message: `path traversal rejected: ${msg.path}`,
          });
        } else {
          reply({
            type: 'file_list_result',
            request_id: msg.request_id,
            path: msg.path,
            entries: [
              {
                name: 'a.txt',
                path: `${msg.path}/a.txt`,
                size: 5,
                mtime_ms: 1000,
                kind: 'file',
                hidden: false,
                is_symlink: false,
              },
            ],
            offset: msg.offset,
            limit: msg.limit,
            total: 1,
            has_more: false,
            truncated: false,
          });
        }
        break;
      case 'file_stat':
        reply({
          type: 'file_stat_result',
          request_id: msg.request_id,
          path: msg.path,
          size: DATA.length,
          mtime_ms: 111,
          kind: 'file',
          hidden: false,
          is_symlink: false,
        });
        break;
      case 'file_save':
        if (msg.expected_hash === 'stale') {
          reply({
            type: 'file_error',
            request_id: msg.request_id,
            path: msg.path,
            code: 'conflict',
            message: `file changed on disk: ${msg.path}`,
          });
        } else {
          reply({
            type: 'file_save_result',
            request_id: msg.request_id,
            path: msg.path,
            mtime_ms: 1234,
            hash: 'newhash',
            size: Buffer.byteLength(msg.content),
          });
        }
        break;
      case 'file_create':
        reply({
          type: 'file_create_result',
          request_id: msg.request_id,
          path: msg.path,
          kind: msg.kind,
        });
        break;
      case 'file_rename':
        reply({
          type: 'file_rename_result',
          request_id: msg.request_id,
          path: msg.path,
          new_path: msg.path.replace(/[^/\\]+$/, msg.new_name),
        });
        break;
      case 'file_move':
        reply({
          type: 'file_move_result',
          request_id: msg.request_id,
          src: msg.src,
          dest: msg.dest,
        });
        break;
      case 'file_copy':
        reply({
          type: 'file_copy_result',
          request_id: msg.request_id,
          src: msg.src,
          dest: msg.dest,
          copied_files: 1,
          copied_dirs: 0,
        });
        break;
      case 'file_delete':
        if (!msg.confirm) {
          reply({
            type: 'file_delete_preview',
            request_id: msg.request_id,
            path: msg.path,
            item_count: 3,
            symlink_count: 1,
            requires_confirm: true,
          });
        } else {
          reply({
            type: 'file_delete_result',
            request_id: msg.request_id,
            path: msg.path,
            deleted_count: 3,
            symlinks_not_followed: msg.follow_symlinks ? 1 : 0,
          });
        }
        break;
      case 'file_read_range': {
        const offset = Number(msg.offset);
        const want = Math.min(Number(msg.length), FILE_RANGE_CHUNK);
        const slice = DATA.subarray(offset, Math.min(DATA.length, offset + want));
        reply({
          type: 'file_range_data',
          transfer_id: msg.transfer_id,
          offset,
          bytes: slice.length,
          eof: offset + slice.length >= DATA.length,
        });
        ws.send(encodeFileFrame(msg.transfer_id, 0, slice), { binary: true });
        break;
      }
      case 'file_zip_start':
        state.zipTransfer = msg.transfer_id;
        reply({
          type: 'file_zip_ready',
          request_id: msg.request_id,
          transfer_id: msg.transfer_id,
          path: msg.path,
          size: ZIP.length,
          entry_count: 2,
        });
        break;
      case 'file_zip_range': {
        const offset = Number(msg.offset);
        const want = Math.min(Number(msg.length), FILE_RANGE_CHUNK);
        const slice = ZIP.subarray(offset, Math.min(ZIP.length, offset + want));
        reply({
          type: 'file_range_data',
          transfer_id: msg.chunk_id,
          offset,
          bytes: slice.length,
          eof: offset + slice.length >= ZIP.length,
        });
        ws.send(encodeFileFrame(msg.chunk_id, 0, slice), { binary: true });
        break;
      }
      case 'file_zip_close':
        state.zipClosed.push(msg.transfer_id);
        break;
      case 'file_upload_start': {
        const existing = state.uploads.get(msg.upload_id);
        reply({
          type: 'file_upload_started',
          request_id: msg.request_id,
          upload_id: msg.upload_id,
          path: msg.path,
          total_size: msg.total_size,
          received_bytes: existing ? existing.received : 0,
          resumed: Boolean(existing && existing.received > 0),
          restarted: false,
        });
        break;
      }
      case 'file_upload_chunk': {
        const raw = Buffer.from(msg.data_b64, 'base64');
        const existing = state.uploads.get(msg.upload_id) || {
          path: msg.path,
          total_size: msg.total_size,
          received: 0,
          chunks: [],
        };
        state.seenUploadChunks.push({ offset: msg.offset, length: raw.length, last: msg.last });
        if (msg.offset !== existing.received) {
          reply({
            type: 'file_error',
            request_id: msg.request_id,
            path: msg.path,
            code: 'offset_mismatch',
            message: `upload offset mismatch: got ${msg.offset}, expected ${existing.received}`,
            expected_offset: existing.received,
          });
          break;
        }
        existing.received += raw.length;
        existing.chunks.push(raw);
        state.uploads.set(msg.upload_id, existing);
        if (msg.last && existing.received === msg.total_size) {
          state.completedUploads.set(msg.upload_id, existing);
          reply({
            type: 'file_upload_done',
            request_id: msg.request_id,
            upload_id: msg.upload_id,
            path: msg.path,
            size: existing.received,
          });
        } else if (msg.last) {
          reply({
            type: 'file_error',
            request_id: msg.request_id,
            path: msg.path,
            code: 'incomplete_upload',
            message: `upload incomplete: received ${existing.received} of ${msg.total_size}`,
          });
        } else {
          reply({
            type: 'file_upload_progress',
            request_id: msg.request_id,
            upload_id: msg.upload_id,
            received_bytes: existing.received,
            total_size: msg.total_size,
            complete: false,
          });
        }
        break;
      }
      case 'file_upload_status': {
        const existing = state.uploads.get(msg.upload_id);
        const completed = state.completedUploads.get(msg.upload_id);
        reply({
          type: 'file_upload_status_result',
          request_id: msg.request_id,
          upload_id: msg.upload_id,
          path: msg.path,
          state: completed ? 'complete' : existing ? 'incomplete' : 'not_found',
          received_bytes: completed
            ? completed.received
            : existing
              ? existing.received
              : 0,
          total_size: msg.total_size,
        });
        break;
      }
      case 'file_upload_abort': {
        const existed = state.uploads.delete(msg.upload_id);
        reply({
          type: 'file_upload_aborted',
          request_id: msg.request_id,
          upload_id: msg.upload_id,
          aborted: true,
          existed,
        });
        break;
      }
      default:
        break;
    }
  });
}

async function setup() {
  const db = openDb(':memory:');
  createUser(db, 'kabir', 'hunter2');
  const panel = createPanel({ db, heartbeatIntervalMs: 5000, offlineAfterMs: 30_000 });
  const { port } = await panel.listen(0, '127.0.0.1');
  const base = `http://127.0.0.1:${port}`;
  const cookie = await login(base);
  const tok = createEnrolmentToken(db, { label: 'files-test' });
  const enrolled = exchangeEnrolmentToken(
    db,
    tok.token,
    { name: 'Files Box', hostname: 'box', os: 'linux', nodeVersion: '0.1.0' },
    { wsUrl: `ws://127.0.0.1:${port}/node/ws` }
  );
  assert.equal(enrolled.ok, true);
  const machineId = enrolled.machine.machine_id ?? enrolled.machine.id;
  const state = {
    messages: [],
    uploads: new Map(),
    completedUploads: new Map(),
    seenUploadChunks: [],
    zipTransfer: null,
    zipClosed: [],
  };
  const connectNode = async () => {
    const ws = await openWs(enrolled.wsUrl, {
      'x-pilcrow-machine-id': machineId,
      authorization: `Bearer ${enrolled.machine.key}`,
    });
    attachFakeNode(ws, state);
    return ws;
  };
  const request = async (method, pathname, body, extraHeaders = {}) => {
    const headers = { cookie, ...extraHeaders };
    let payload;
    if (body !== undefined) {
      if (Buffer.isBuffer(body)) {
        headers['content-type'] = 'application/octet-stream';
        payload = body;
      } else {
        headers['content-type'] = 'application/json';
        payload = JSON.stringify(body);
      }
    }
    return fetch(`${base}${pathname}`, { method, headers, body: payload });
  };
  const cleanup = async () => {
    await sleep(50);
    await panel.close();
    await sleep(20);
    db.close();
  };
  return { db, panel, port, base, cookie, machineId, state, connectNode, request, cleanup };
}

test('files API: auth, machine checks, CRUD relay, error mapping', async () => {
  const ctx = await setup();
  const node = await ctx.connectNode();
  try {
    // Unauthenticated requests are rejected.
    const unauth = await fetch(`${ctx.base}/api/files/list?machine_id=${ctx.machineId}&path=%2Ftmp`);
    assert.equal(unauth.status, 401);

    // Unknown machine is a clean 404.
    const unknown = await ctx.request('GET', `/api/files/list?machine_id=m_missing&path=%2Ftmp`);
    assert.equal(unknown.status, 404);
    assert.equal((await unknown.json()).code, 'machine_not_found');

    // List relay carries pagination/sort/search/hidden parameters.
    const list = await ctx.request(
      'GET',
      `/api/files/list?machine_id=${ctx.machineId}&path=%2Fhome%2Fkabir&offset=5&limit=10&sort=size&order=desc&hidden=1&search=txt`
    );
    assert.equal(list.status, 200);
    const listBody = await list.json();
    assert.equal(listBody.entries[0].name, 'a.txt');
    const listMsg = ctx.state.messages.find((m) => m.type === 'file_list');
    assert.deepEqual(
      {
        path: listMsg.path,
        offset: listMsg.offset,
        limit: listMsg.limit,
        sort: listMsg.sort,
        order: listMsg.order,
        hidden: listMsg.hidden,
        search: listMsg.search,
      },
      {
        path: '/home/kabir',
        offset: 5,
        limit: 10,
        sort: 'size',
        order: 'desc',
        hidden: true,
        search: 'txt',
      }
    );

    // Create, save (conflict -> 409), rename, move, copy, delete preview/confirm.
    const create = await ctx.request('POST', '/api/files/create', {
      machine_id: ctx.machineId,
      path: '/home/kabir/new',
      kind: 'folder',
    });
    assert.equal(create.status, 200);
    assert.equal((await create.json()).kind, 'folder');

    const saved = await ctx.request('POST', '/api/files/save', {
      machine_id: ctx.machineId,
      path: '/home/kabir/a.txt',
      content: 'hello',
      expected_mtime_ms: 10,
      expected_hash: 'abc',
    });
    assert.equal(saved.status, 200);
    assert.equal((await saved.json()).hash, 'newhash');

    const conflict = await ctx.request('POST', '/api/files/save', {
      machine_id: ctx.machineId,
      path: '/home/kabir/a.txt',
      content: 'hello',
      expected_hash: 'stale',
    });
    assert.equal(conflict.status, 409);
    const conflictBody = await conflict.json();
    assert.equal(conflictBody.code, 'conflict');
    assert.match(conflictBody.message, /changed on disk/);

    const renamed = await ctx.request('POST', '/api/files/rename', {
      machine_id: ctx.machineId,
      path: '/home/kabir/a.txt',
      new_name: 'b.txt',
    });
    assert.equal((await renamed.json()).new_path, '/home/kabir/b.txt');

    const moved = await ctx.request('POST', '/api/files/move', {
      machine_id: ctx.machineId,
      src: '/home/kabir/b.txt',
      dest: '/home/kabir/archive/b.txt',
    });
    assert.equal(moved.status, 200);
    assert.equal((await moved.json()).dest, '/home/kabir/archive/b.txt');

    const copied = await ctx.request('POST', '/api/files/copy', {
      machine_id: ctx.machineId,
      src: '/home/kabir/archive/b.txt',
      dest: '/home/kabir/archive/c.txt',
      recursive: false,
    });
    assert.equal(copied.status, 200);
    assert.equal((await copied.json()).copied_files, 1);

    const preview = await ctx.request('POST', '/api/files/delete', {
      machine_id: ctx.machineId,
      path: '/home/kabir/archive',
      recursive: true,
      confirm: false,
    });
    const previewBody = await preview.json();
    assert.equal(previewBody.item_count, 3);
    assert.equal(previewBody.requires_confirm, true);

    const confirmed = await ctx.request('POST', '/api/files/delete', {
      machine_id: ctx.machineId,
      path: '/home/kabir/archive',
      recursive: true,
      confirm: true,
      follow_symlinks: true,
    });
    const confirmedBody = await confirmed.json();
    assert.equal(confirmedBody.deleted_count, 3);
    assert.equal(confirmedBody.symlinks_not_followed, 1);

    // Permission denied names the path and maps to 403, no crash.
    const denied = await ctx.request(
      'GET',
      `/api/files/list?machine_id=${ctx.machineId}&path=${encodeURIComponent('/root/denied')}`
    );
    assert.equal(denied.status, 403);
    const deniedBody = await denied.json();
    assert.equal(deniedBody.code, 'permission_denied');
    assert.equal(deniedBody.path, '/root/denied');
    assert.match(deniedBody.message, /permission denied: \/root\/denied/);

    // Path traversal maps to 400.
    const traversal = await ctx.request(
      'GET',
      `/api/files/list?machine_id=${ctx.machineId}&path=${encodeURIComponent('/home/../etc')}`
    );
    assert.equal(traversal.status, 400);
    assert.equal((await traversal.json()).code, 'path_traversal');

    // Server still responds after errors.
    const health = await fetch(`${ctx.base}/healthz`);
    assert.equal(health.status, 200);
  } finally {
    node.close();
    await ctx.cleanup();
  }
});

test('download honours HTTP Range through the relay and never inlines unsafe types', async () => {
  const ctx = await setup();
  const node = await ctx.connectNode();
  try {
    // Full download streams every byte, pulled in bounded chunks.
    ctx.state.messages.length = 0;
    const full = await ctx.request(
      'GET',
      `/api/files/download?machine_id=${ctx.machineId}&path=${encodeURIComponent('/videos/clip.mp4')}`
    );
    assert.equal(full.status, 200);
    assert.equal(full.headers.get('accept-ranges'), 'bytes');
    assert.equal(full.headers.get('content-type'), 'video/mp4');
    assert.equal(full.headers.get('content-length'), String(DATA.length));
    assert.match(full.headers.get('content-disposition'), /^inline; filename="clip.mp4"$/);
    const fullBuf = Buffer.from(await full.arrayBuffer());
    assert.equal(fullBuf.length, DATA.length);
    assert.equal(crypto.createHash('sha256').update(fullBuf).digest('hex'), DATA_SHA);
    const rangeReqs = ctx.state.messages.filter((m) => m.type === 'file_read_range');
    assert.ok(rangeReqs.length >= 3, `expected multiple pulls, got ${rangeReqs.length}`);
    for (const r of rangeReqs) {
      assert.ok(r.length <= FILE_RANGE_CHUNK, 'range pull must be bounded');
    }

    // Seek near 90% of the file: 206 with exact Content-Range and bytes.
    ctx.state.messages.length = 0;
    const start = Math.floor(DATA.length * 0.9);
    const seek = await ctx.request(
      'GET',
      `/api/files/download?machine_id=${ctx.machineId}&path=${encodeURIComponent('/videos/clip.mp4')}`,
      undefined,
      { range: `bytes=${start}-` }
    );
    assert.equal(seek.status, 206);
    assert.equal(
      seek.headers.get('content-range'),
      `bytes ${start}-${DATA.length - 1}/${DATA.length}`
    );
    assert.equal(seek.headers.get('content-length'), String(DATA.length - start));
    const seekBuf = Buffer.from(await seek.arrayBuffer());
    assert.deepEqual(seekBuf, DATA.subarray(start));
    assert.ok(ctx.state.messages.some((m) => m.type === 'file_read_range' && m.offset === start));

    // Exact bounded range.
    const exact = await ctx.request(
      'GET',
      `/api/files/download?machine_id=${ctx.machineId}&path=${encodeURIComponent('/videos/clip.mp4')}`,
      undefined,
      { range: 'bytes=100000-100099' }
    );
    assert.equal(exact.status, 206);
    assert.equal(exact.headers.get('content-range'), `bytes 100000-100099/${DATA.length}`);
    assert.deepEqual(Buffer.from(await exact.arrayBuffer()), DATA.subarray(100000, 100100));

    // Suffix range.
    const suffix = await ctx.request(
      'GET',
      `/api/files/download?machine_id=${ctx.machineId}&path=${encodeURIComponent('/videos/clip.mp4')}`,
      undefined,
      { range: 'bytes=-50' }
    );
    assert.equal(suffix.status, 206);
    assert.deepEqual(Buffer.from(await suffix.arrayBuffer()), DATA.subarray(DATA.length - 50));

    // Out-of-bounds range -> 416 with total size.
    const bad = await ctx.request(
      'GET',
      `/api/files/download?machine_id=${ctx.machineId}&path=${encodeURIComponent('/videos/clip.mp4')}`,
      undefined,
      { range: `bytes=${DATA.length}-` }
    );
    assert.equal(bad.status, 416);
    assert.equal(bad.headers.get('content-range'), `bytes */${DATA.length}`);

    // HTML/JS/SVG are never served inline (no execution from preview).
    for (const name of ['evil.html', 'evil.js', 'evil.svg']) {
      const res = await ctx.request(
        'GET',
        `/api/files/download?machine_id=${ctx.machineId}&path=${encodeURIComponent(`/tmp/${name}`)}`
      );
      assert.equal(res.status, 200);
      assert.equal(res.headers.get('content-type'), 'application/octet-stream');
      assert.match(res.headers.get('content-disposition'), /^attachment;/);
      assert.equal(res.headers.get('x-content-type-options'), 'nosniff');
      await res.arrayBuffer();
    }
  } finally {
    node.close();
    await ctx.cleanup();
  }
});

test('chunked upload relays progress and stays honest when the machine drops', async () => {
  const ctx = await setup();
  let node = await ctx.connectNode();
  try {
    const path = '/home/kabir/big.bin';
    const total = 11;
    const startRes = await ctx.request('POST', '/api/files/upload/start', {
      machine_id: ctx.machineId,
      path,
      total_size: total,
      upload_id: 'up-test-1',
    });
    assert.equal(startRes.status, 200);
    const started = await startRes.json();
    assert.equal(started.upload_id, 'up-test-1');
    assert.equal(started.received_bytes, 0);
    assert.equal(started.chunk_size, FILE_CHUNK_SIZE);

    const q = (extra) =>
      `/api/files/upload/chunk?machine_id=${ctx.machineId}&upload_id=up-test-1&path=${encodeURIComponent(path)}&total_size=${total}&${extra}`;

    const chunk1 = await ctx.request('POST', q('offset=0&last=0'), Buffer.from('hello'));
    assert.equal(chunk1.status, 200);
    const progress = await chunk1.json();
    assert.equal(progress.received_bytes, 5);
    assert.equal(progress.complete, false);

    // Wrong offset is rejected cleanly with expected_offset.
    const badOffset = await ctx.request('POST', q('offset=0&last=0'), Buffer.from('hello'));
    assert.equal(badOffset.status, 409);
    const badBody = await badOffset.json();
    assert.equal(badBody.code, 'offset_mismatch');
    assert.equal(badBody.expected_offset, 5);

    const chunk2 = await ctx.request('POST', q('offset=5&last=1'), Buffer.from(' world'));
    assert.equal(chunk2.status, 200);
    const done = await chunk2.json();
    assert.equal(done.type, 'file_upload_done');
    assert.equal(done.size, 11);
    const completed = ctx.state.completedUploads.get('up-test-1');
    assert.equal(Buffer.concat(completed.chunks).toString(), 'hello world');
    assert.deepEqual(ctx.state.seenUploadChunks.map((c) => c.offset), [0, 0, 5]);

    // Machine drops mid-upload: the chunk fails as machine_offline, never done.
    const path2 = '/home/kabir/partial.bin';
    const start2 = await ctx.request('POST', '/api/files/upload/start', {
      machine_id: ctx.machineId,
      path: path2,
      total_size: 10,
      upload_id: 'up-test-2',
    });
    assert.equal(start2.status, 200);
    const q2 = (extra) =>
      `/api/files/upload/chunk?machine_id=${ctx.machineId}&upload_id=up-test-2&path=${encodeURIComponent(path2)}&total_size=10&${extra}`;
    const p1 = await ctx.request('POST', q2('offset=0&last=0'), Buffer.from('1234'));
    assert.equal(p1.status, 200);
    assert.equal((await p1.json()).received_bytes, 4);

    node.close();
    await sleep(50);
    const dropped = await ctx.request('POST', q2('offset=4&last=1'), Buffer.from('567890'));
    assert.equal(dropped.status, 503);
    const droppedBody = await dropped.json();
    assert.equal(droppedBody.code, 'machine_offline');
    assert.equal(ctx.state.completedUploads.has('up-test-2'), false);
    assert.equal(ctx.state.uploads.get('up-test-2').received, 4);

    // Offline status check also reports machine_offline (not complete).
    const statusOffline = await ctx.request(
      'GET',
      `/api/files/upload/status?machine_id=${ctx.machineId}&upload_id=up-test-2&path=${encodeURIComponent(path2)}&total_size=10`
    );
    assert.equal(statusOffline.status, 503);
    assert.equal((await statusOffline.json()).code, 'machine_offline');

    // Reconnect: status reports incomplete with the partial offset, and resume works.
    node = await ctx.connectNode();
    const status = await ctx.request(
      'GET',
      `/api/files/upload/status?machine_id=${ctx.machineId}&upload_id=up-test-2&path=${encodeURIComponent(path2)}&total_size=10`
    );
    assert.equal(status.status, 200);
    const statusBody = await status.json();
    assert.equal(statusBody.state, 'incomplete');
    assert.equal(statusBody.received_bytes, 4);

    const resumeStart = await ctx.request('POST', '/api/files/upload/start', {
      machine_id: ctx.machineId,
      path: path2,
      total_size: 10,
      upload_id: 'up-test-2',
    });
    const resumed = await resumeStart.json();
    assert.equal(resumed.received_bytes, 4);
    assert.equal(resumed.resumed, true);

    const p2 = await ctx.request('POST', q2('offset=4&last=1'), Buffer.from('567890'));
    assert.equal(p2.status, 200);
    assert.equal((await p2.json()).type, 'file_upload_done');
    assert.equal(
      Buffer.concat(ctx.state.completedUploads.get('up-test-2').chunks).toString(),
      '1234567890'
    );

    // Abort removes partial on the node.
    const abort = await ctx.request('POST', '/api/files/upload/abort', {
      machine_id: ctx.machineId,
      upload_id: 'up-test-2',
      path: path2,
    });
    assert.equal(abort.status, 200);
    assert.equal(ctx.state.uploads.has('up-test-2'), false);
  } finally {
    node.close();
    await ctx.cleanup();
  }
});

test('folder zip streams in chunks and closes the node transfer', async () => {
  const ctx = await setup();
  const node = await ctx.connectNode();
  try {
    const res = await ctx.request(
      'GET',
      `/api/files/zip?machine_id=${ctx.machineId}&path=${encodeURIComponent('/home/kabir/project')}`
    );
    assert.equal(res.status, 200);
    assert.equal(res.headers.get('content-type'), 'application/zip');
    assert.match(res.headers.get('content-disposition'), /^attachment; filename="project\.zip"$/);
    assert.equal(res.headers.get('content-length'), String(ZIP.length));
    const buf = Buffer.from(await res.arrayBuffer());
    assert.equal(buf.length, ZIP.length);
    assert.equal(crypto.createHash('sha256').update(buf).digest('hex'), ZIP_SHA);
    const zipRanges = ctx.state.messages.filter((m) => m.type === 'file_zip_range');
    assert.ok(zipRanges.length >= 3, `expected multiple zip pulls, got ${zipRanges.length}`);
    for (const r of zipRanges) assert.ok(r.length <= FILE_RANGE_CHUNK);
    // zip_close is sent right after the response ends; allow it to arrive.
    for (let i = 0; i < 100 && ctx.state.zipClosed.length === 0; i++) {
      await sleep(10);
    }
    assert.equal(ctx.state.zipClosed.length, 1);
    assert.equal(ctx.state.zipClosed[0], ctx.state.zipTransfer);
  } finally {
    node.close();
    await ctx.cleanup();
  }
});
