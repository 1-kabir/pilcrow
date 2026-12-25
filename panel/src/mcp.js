import { getMachine } from './tokens.js';
import { WORK_SESSION_TTL_DAYS } from './work-sessions.js';

/** Version stamped on every tool schema and the MCP server info. */
export const MCP_TOOL_SCHEMA_VERSION = '1';
export const MCP_PROTOCOL_VERSION = '2025-03-26';
export const MCP_SERVER_NAME = 'pilcrow';
export const MCP_SERVER_VERSION = '0.1.0';

const S = (description) => ({ type: 'string', description });
const N = (description) => ({ type: 'number', description });
const I = (description) => ({ type: 'integer', description });
const B = (description) => ({ type: 'boolean', description });

const SESSION_PROP = S(
  'Work session ID returned by create_work_session. Required on every tool call after creation.'
);
const TARGET_PROPS = {
  target: {
    type: 'string',
    enum: ['session', 'main'],
    description:
      "Work on this work session (default) or on the user's main session. Main requires an approved attach.",
  },
  main_attach_id: S('Attach ID from main_session_attach_request. Required when target is main.'),
};
const MACHINE_PROP = S('Machine ID from list_machines.');
const TAB_PROP = S('Browser tab ID. Defaults to the active tab.');

function schema(properties, required = []) {
  return { type: 'object', properties, required, additionalProperties: false };
}

/** Tool list with schema version 1. Every tool except create_work_session needs session_id. */
export function buildMcpTools() {
  const defs = [
    {
      name: 'create_work_session',
      description:
        'Create an agent work session. Returns the session ID and its expiry, exactly 14 days after creation. No silent renewal.',
      inputSchema: schema({}, []),
    },
    {
      name: 'get_work_session',
      description: 'Get metadata for the current work session: expiry, machines touched, open terminals and browsers.',
      inputSchema: schema({ session_id: SESSION_PROP }, ['session_id']),
    },
    {
      name: 'archive_work_session',
      description:
        'Manually archive this work session. Ends its terminals and browsers with verified cleanup. Archived sessions are read-only history.',
      inputSchema: schema({ session_id: SESSION_PROP }, ['session_id']),
    },
    {
      name: 'list_machines',
      description: 'List machines enrolled in this panel with online state.',
      inputSchema: schema({ session_id: SESSION_PROP }, ['session_id']),
    },

    // ---- files ----
    {
      name: 'files_list',
      description: 'List a directory on a machine.',
      inputSchema: schema(
        {
          session_id: SESSION_PROP,
          machine_id: MACHINE_PROP,
          path: S('Absolute directory path.'),
          offset: I('Entry offset, default 0.'),
          limit: I('Maximum entries, default 100, max 1000.'),
          sort: { type: 'string', enum: ['name', 'size', 'mtime', 'kind'] },
          order: { type: 'string', enum: ['asc', 'desc'] },
          hidden: B('Include hidden entries.'),
          search: S('Filter entries by name.'),
        },
        ['session_id', 'machine_id', 'path']
      ),
    },
    {
      name: 'files_stat',
      description: 'Get metadata for a file or folder.',
      inputSchema: schema({ session_id: SESSION_PROP, machine_id: MACHINE_PROP, path: S('Path.') }, [
        'session_id',
        'machine_id',
        'path',
      ]),
    },
    {
      name: 'files_read',
      description: 'Read a UTF-8 text file.',
      inputSchema: schema({ session_id: SESSION_PROP, machine_id: MACHINE_PROP, path: S('File path.') }, [
        'session_id',
        'machine_id',
        'path',
      ]),
    },
    {
      name: 'files_save',
      description: 'Write UTF-8 text to a file. Uses optimistic concurrency when expected_mtime_ms or expected_hash is given.',
      inputSchema: schema(
        {
          session_id: SESSION_PROP,
          machine_id: MACHINE_PROP,
          path: S('File path.'),
          content: S('Full file content.'),
          expected_mtime_ms: I('Fail with conflict if the file mtime differs.'),
          expected_hash: S('Fail with conflict if the file hash differs.'),
          force: B('Overwrite despite a conflict.'),
        },
        ['session_id', 'machine_id', 'path', 'content']
      ),
    },
    {
      name: 'files_create',
      description: 'Create a file or folder.',
      inputSchema: schema(
        {
          session_id: SESSION_PROP,
          machine_id: MACHINE_PROP,
          path: S('New path.'),
          kind: { type: 'string', enum: ['file', 'folder'] },
        },
        ['session_id', 'machine_id', 'path', 'kind']
      ),
    },
    {
      name: 'files_rename',
      description: 'Rename a file or folder in place.',
      inputSchema: schema(
        {
          session_id: SESSION_PROP,
          machine_id: MACHINE_PROP,
          path: S('Existing path.'),
          new_name: S('New base name.'),
        },
        ['session_id', 'machine_id', 'path', 'new_name']
      ),
    },
    {
      name: 'files_move',
      description: 'Move a file or folder.',
      inputSchema: schema(
        {
          session_id: SESSION_PROP,
          machine_id: MACHINE_PROP,
          src: S('Source path.'),
          dest: S('Destination path.'),
        },
        ['session_id', 'machine_id', 'src', 'dest']
      ),
    },
    {
      name: 'files_copy',
      description: 'Copy a file or folder.',
      inputSchema: schema(
        {
          session_id: SESSION_PROP,
          machine_id: MACHINE_PROP,
          src: S('Source path.'),
          dest: S('Destination path.'),
          recursive: B('Copy folders recursively.'),
        },
        ['session_id', 'machine_id', 'src', 'dest']
      ),
    },
    {
      name: 'files_delete',
      description: 'Delete a file or folder. Requires confirm=true.',
      inputSchema: schema(
        {
          session_id: SESSION_PROP,
          machine_id: MACHINE_PROP,
          path: S('Path to delete.'),
          recursive: B('Delete folders recursively.'),
          confirm: B('Must be true to delete.'),
          follow_symlinks: B('Follow symlinks (default false).'),
        },
        ['session_id', 'machine_id', 'path', 'confirm']
      ),
    },

    // ---- terminals ----
    {
      name: 'terminal_start',
      description:
        'Start a persistent terminal that lives for the work session (feature 02 semantics). The process survives agent reconnects.',
      inputSchema: schema(
        {
          session_id: SESSION_PROP,
          machine_id: MACHINE_PROP,
          name: S('Optional terminal name.'),
          shell: S('Optional shell.'),
          cols: I('Columns, default 80.'),
          rows: I('Rows, default 24.'),
        },
        ['session_id', 'machine_id']
      ),
    },
    {
      name: 'terminal_list',
      description:
        "List terminals. With target=session lists this work session's terminals; with target=main (approved attach) lists the user's live terminals.",
      inputSchema: schema(
        {
          session_id: SESSION_PROP,
          machine_id: S('Optional machine filter.'),
          ...TARGET_PROPS,
        },
        ['session_id']
      ),
    },
    {
      name: 'terminal_type',
      description: 'Type text into a terminal in this session (or the user main-session terminal when attached).',
      inputSchema: schema(
        {
          session_id: SESSION_PROP,
          machine_id: MACHINE_PROP,
          terminal_id: I('Terminal session ID.'),
          text: S('Text to type.'),
          ...TARGET_PROPS,
        },
        ['session_id', 'machine_id', 'terminal_id', 'text']
      ),
    },
    {
      name: 'terminal_key',
      description:
        'Send a named special key to a terminal, for example "Enter", "Tab", "Escape", "Up", "F1" or "ctrl+c" to interrupt.',
      inputSchema: schema(
        {
          session_id: SESSION_PROP,
          machine_id: MACHINE_PROP,
          terminal_id: I('Terminal session ID.'),
          key: S('Key name such as Enter, Tab, Escape, Up, F5, ctrl+c.'),
          ...TARGET_PROPS,
        },
        ['session_id', 'machine_id', 'terminal_id', 'key']
      ),
    },
    {
      name: 'terminal_read_output',
      description: 'Read the terminal scrollback (output) for a terminal.',
      inputSchema: schema(
        {
          session_id: SESSION_PROP,
          machine_id: MACHINE_PROP,
          terminal_id: I('Terminal session ID.'),
          max_bytes: I('Maximum tail bytes to return, default 65536, max 262144.'),
          ...TARGET_PROPS,
        },
        ['session_id', 'machine_id', 'terminal_id']
      ),
    },
    {
      name: 'terminal_resize',
      description: 'Resize a terminal.',
      inputSchema: schema(
        {
          session_id: SESSION_PROP,
          machine_id: MACHINE_PROP,
          terminal_id: I('Terminal session ID.'),
          cols: I('Columns.'),
          rows: I('Rows.'),
          ...TARGET_PROPS,
        },
        ['session_id', 'machine_id', 'terminal_id', 'cols', 'rows']
      ),
    },
    {
      name: 'terminal_rename',
      description: 'Rename a terminal.',
      inputSchema: schema(
        {
          session_id: SESSION_PROP,
          machine_id: MACHINE_PROP,
          terminal_id: I('Terminal session ID.'),
          name: S('New name.'),
          ...TARGET_PROPS,
        },
        ['session_id', 'machine_id', 'terminal_id', 'name']
      ),
    },
    {
      name: 'terminal_end',
      description: 'End a terminal owned by this work session. Cleanup is verified by the node.',
      inputSchema: schema(
        {
          session_id: SESSION_PROP,
          machine_id: MACHINE_PROP,
          terminal_id: I('Terminal session ID.'),
        },
        ['session_id', 'machine_id', 'terminal_id']
      ),
    },

    // ---- browser ----
    {
      name: 'browser_detect',
      description: 'Detect Chromium-family browsers and profiles on a machine.',
      inputSchema: schema({ session_id: SESSION_PROP, machine_id: MACHINE_PROP }, [
        'session_id',
        'machine_id',
      ]),
    },
    {
      name: 'browser_launch',
      description:
        'Launch the real browser on a machine with its real profile (or an explicitly labelled fallback). Owned by this work session.',
      inputSchema: schema(
        {
          session_id: SESSION_PROP,
          machine_id: MACHINE_PROP,
          browser_id: S('Browser ID from browser_detect, for example brave, chrome, edge.'),
          profile_id: S('Optional profile ID from browser_detect.'),
          allow_fallback: B('Allow a labelled fallback profile when the real profile is locked.'),
          headless: B('Force headless mode.'),
          window_width: I('Window width.'),
          window_height: I('Window height.'),
        },
        ['session_id', 'machine_id', 'browser_id']
      ),
    },
    {
      name: 'browser_status',
      description: "Get browser state and tabs for this session's browser (or the user's browser with target=main).",
      inputSchema: schema(
        { session_id: SESSION_PROP, machine_id: MACHINE_PROP, ...TARGET_PROPS },
        ['session_id', 'machine_id']
      ),
    },
    {
      name: 'browser_screenshot',
      description: 'Capture a JPEG screenshot of a browser tab through CDP Page.captureScreenshot.',
      inputSchema: schema(
        { session_id: SESSION_PROP, machine_id: MACHINE_PROP, tab_id: TAB_PROP, ...TARGET_PROPS },
        ['session_id', 'machine_id']
      ),
    },
    {
      name: 'browser_click',
      description: 'Click in the browser page through the CDP Input domain.',
      inputSchema: schema(
        {
          session_id: SESSION_PROP,
          machine_id: MACHINE_PROP,
          x: N('X coordinate in CSS pixels.'),
          y: N('Y coordinate in CSS pixels.'),
          button: { type: 'string', enum: ['left', 'right', 'middle'] },
          click_count: I('Click count 1..3.'),
          modifiers: {
            type: 'array',
            items: { type: 'string', enum: ['alt', 'ctrl', 'meta', 'shift'] },
          },
          tab_id: TAB_PROP,
          ...TARGET_PROPS,
        },
        ['session_id', 'machine_id', 'x', 'y']
      ),
    },
    {
      name: 'browser_type',
      description: 'Insert text into the focused element through the CDP Input domain.',
      inputSchema: schema(
        {
          session_id: SESSION_PROP,
          machine_id: MACHINE_PROP,
          text: S('Text to insert.'),
          tab_id: TAB_PROP,
          ...TARGET_PROPS,
        },
        ['session_id', 'machine_id', 'text']
      ),
    },
    {
      name: 'browser_key',
      description: 'Send a special key to the browser through the CDP Input domain.',
      inputSchema: schema(
        {
          session_id: SESSION_PROP,
          machine_id: MACHINE_PROP,
          key: S('Key name, for example Enter, Tab, Escape, Backspace, ArrowDown, F5.'),
          modifiers: {
            type: 'array',
            items: { type: 'string', enum: ['alt', 'ctrl', 'meta', 'shift'] },
          },
          tab_id: TAB_PROP,
          ...TARGET_PROPS,
        },
        ['session_id', 'machine_id', 'key']
      ),
    },
    {
      name: 'browser_scroll',
      description: 'Scroll the browser page through the CDP Input domain.',
      inputSchema: schema(
        {
          session_id: SESSION_PROP,
          machine_id: MACHINE_PROP,
          x: N('X coordinate.'),
          y: N('Y coordinate.'),
          delta_x: N('Horizontal scroll delta.'),
          delta_y: N('Vertical scroll delta.'),
          tab_id: TAB_PROP,
          ...TARGET_PROPS,
        },
        ['session_id', 'machine_id', 'x', 'y']
      ),
    },
    {
      name: 'browser_tabs',
      description: 'List, switch, open or close browser tabs.',
      inputSchema: schema(
        {
          session_id: SESSION_PROP,
          machine_id: MACHINE_PROP,
          action: { type: 'string', enum: ['list', 'switch', 'open', 'close'] },
          tab_id: S('Tab ID for switch or close.'),
          url: S('URL for open.'),
          ...TARGET_PROPS,
        },
        ['session_id', 'machine_id', 'action']
      ),
    },
    {
      name: 'browser_navigate',
      description: 'Navigate a browser tab: goto, back, forward or reload.',
      inputSchema: schema(
        {
          session_id: SESSION_PROP,
          machine_id: MACHINE_PROP,
          action: { type: 'string', enum: ['goto', 'back', 'forward', 'reload'] },
          url: S('URL for goto (http, https or about:blank).'),
          tab_id: S('Tab ID.'),
          ...TARGET_PROPS,
        },
        ['session_id', 'machine_id', 'action']
      ),
    },
    {
      name: 'browser_close',
      description: "Close this work session's browser and verify the process tree ended.",
      inputSchema: schema({ session_id: SESSION_PROP, machine_id: MACHINE_PROP }, [
        'session_id',
        'machine_id',
      ]),
    },

    // ---- main-session attach ----
    {
      name: 'main_session_attach_request',
      description:
        "Request to attach to the user's main session. The request stays pending until the user explicitly approves it in the panel. Per-attach approval only; there is no standing grant.",
      inputSchema: schema(
        { session_id: SESSION_PROP, reason: S('Short reason shown to the user.') },
        ['session_id']
      ),
    },
    {
      name: 'main_session_attach_status',
      description: 'Check the status of a main-session attach request.',
      inputSchema: schema(
        { session_id: SESSION_PROP, attach_id: S('Attach ID from main_session_attach_request.') },
        ['session_id', 'attach_id']
      ),
    },
    {
      name: 'main_session_detach',
      description: 'Release your approved main-session attach. The user can also detach at any time.',
      inputSchema: schema(
        { session_id: SESSION_PROP, attach_id: S('Attach ID.') },
        ['session_id', 'attach_id']
      ),
    },
  ];
  return defs.map((d) => ({
    ...d,
    _meta: { schema_version: MCP_TOOL_SCHEMA_VERSION },
  }));
}

/** Tools that can target the user's main session with an approved attach. */
const MAIN_CAPABLE = new Set([
  'terminal_list',
  'terminal_type',
  'terminal_key',
  'terminal_read_output',
  'terminal_resize',
  'terminal_rename',
  'browser_status',
  'browser_screenshot',
  'browser_click',
  'browser_type',
  'browser_key',
  'browser_scroll',
  'browser_tabs',
  'browser_navigate',
  // Attach-gated so unapproved attempts are denied and logged; after approval
  // these still refuse to destroy main-session resources with invalid_request.
  'terminal_end',
  'browser_close',
]);

class ToolError extends Error {
  constructor(code, message, extra = {}) {
    super(message || code);
    this.code = code;
    this.extra = extra;
  }
}

function normalizeTerminalKey(name) {
  return String(name).trim().toLowerCase().replace(/[_ ]/g, '-');
}

const FIXED_TERMINAL_KEYS = new Set([
  'enter', 'return', 'cr', 'tab', 'backtab', 'shift-tab', 'shift+tab', 'escape', 'esc',
  'backspace', 'bs', 'delete', 'del', 'insert', 'ins', 'up', 'arrow-up', 'arrowup',
  'down', 'arrow-down', 'arrowdown', 'right', 'arrow-right', 'arrowright', 'left',
  'arrow-left', 'arrowleft', 'home', 'end', 'pageup', 'pgup', 'page-up', 'pg-up',
  'pagedown', 'pgdn', 'page-down', 'pg-down', 'pg-dn', 'space',
  'f1', 'f2', 'f3', 'f4', 'f5', 'f6', 'f7', 'f8', 'f9', 'f10', 'f11', 'f12',
]);
const CTRL_SPECIAL_KEYS = new Set(['space', '@', '2', '[', '3', '\\', '4', ']', '5', '^', '6', '?', '7', '/']);

/** Mirrors the node's encode_key() acceptance so bad keys fail before sending. */
export function isKnownTerminalKey(name) {
  const norm = normalizeTerminalKey(name);
  if (!norm) return false;
  const ctrlPrefix = norm.startsWith('ctrl+') ? 5 : norm.startsWith('c-') ? 2 : -1;
  if (ctrlPrefix !== -1) {
    const rest = norm.slice(ctrlPrefix);
    if (CTRL_SPECIAL_KEYS.has(rest)) return true;
    return rest.length === 1 && /^[a-z]$/i.test(rest);
  }
  if (FIXED_TERMINAL_KEYS.has(norm)) return true;
  if (norm.startsWith('alt+')) {
    const rest = norm.slice(4);
    return [...rest].length === 1;
  }
  return false;
}

const BROWSER_MODIFIERS = new Set(['alt', 'ctrl', 'meta', 'shift']);

function toolOk(value) {
  if (value && value.__mcp) return value.__mcp;
  return {
    content: [{ type: 'text', text: JSON.stringify(value) }],
    structuredContent: value,
  };
}

function toolError(code, message, extra = {}) {
  const payload = { error: code, message, ...extra };
  return {
    isError: true,
    content: [{ type: 'text', text: JSON.stringify(payload) }],
    structuredContent: payload,
  };
}

function toToolError(err) {
  if (err instanceof ToolError) return err;
  if (err && typeof err.code === 'string') {
    return new ToolError(err.code, err.message || err.code, err.extra || {});
  }
  return new ToolError('internal_error', err?.message || 'internal error');
}

/**
 * MCP server over HTTP (JSON-RPC 2.0, stateless). All state lives in SQLite or
 * on the nodes, so an agent can disconnect and reconnect freely.
 */
export function createMcpServer({
  db,
  workSessions,
  terminals,
  browser,
  files,
  presence,
  now = () => Date.now(),
}) {
  const tools = buildMcpTools();
  const toolByName = new Map(tools.map((t) => [t.name, t]));
  /** machine_id -> in-flight browser launch (serialises launch/ownership). */
  const browserLaunchLocks = new Map();

  function withBrowserLaunchLock(machineId, fn) {
    const prev = browserLaunchLocks.get(machineId) || Promise.resolve();
    const run = prev.catch(() => {}).then(fn);
    const done = run.then(
      () => {},
      () => {}
    );
    const tracked = done.then(() => {
      if (browserLaunchLocks.get(machineId) === tracked) browserLaunchLocks.delete(machineId);
    });
    browserLaunchLocks.set(machineId, tracked);
    return run;
  }

  function requireString(args, key, { allowEmpty = false } = {}) {
    const v = args[key];
    if (typeof v !== 'string' || (!allowEmpty && !v.trim())) {
      throw new ToolError('invalid_request', `${key} must be a non-empty string`);
    }
    return v;
  }

  function optionalString(args, key) {
    const v = args[key];
    if (v === undefined || v === null) return null;
    if (typeof v !== 'string') throw new ToolError('invalid_request', `${key} must be a string`);
    return v;
  }

  function optionalBool(args, key) {
    const v = args[key];
    if (v === undefined || v === null) return null;
    if (typeof v !== 'boolean') throw new ToolError('invalid_request', `${key} must be a boolean`);
    return v;
  }

  function requireInt(args, key, { min = 1, max = 1_000_000 } = {}) {
    const v = args[key];
    if (!Number.isSafeInteger(v) || v < min || v > max) {
      throw new ToolError('invalid_request', `${key} must be an integer in ${min}..${max}`);
    }
    return v;
  }

  function requireNumber(args, key) {
    const v = args[key];
    if (typeof v !== 'number' || !Number.isFinite(v)) {
      throw new ToolError('invalid_request', `${key} must be a finite number`);
    }
    return v;
  }

  function optionalNumber(args, key) {
    const v = args[key];
    if (v === undefined || v === null) return null;
    if (typeof v !== 'number' || !Number.isFinite(v)) {
      throw new ToolError('invalid_request', `${key} must be a finite number`);
    }
    return v;
  }

  function readModifiers(args) {
    const mods = args.modifiers;
    if (mods === undefined || mods === null) return [];
    if (!Array.isArray(mods) || mods.some((m) => typeof m !== 'string' || !BROWSER_MODIFIERS.has(m))) {
      throw new ToolError('invalid_request', 'modifiers must be an array of alt, ctrl, meta, shift');
    }
    return mods;
  }

  function requireMachineOnline(machineId, audit) {
    const machine = getMachine(db, machineId);
    if (!machine) {
      throw new ToolError('machine_not_found', `unknown machine: ${machineId}`);
    }
    if (audit) audit.machineId = machine.id;
    if (!terminals.isOnline(machine.id)) {
      throw new ToolError(
        'machine_offline',
        `machine "${machine.name}" (${machine.id}) is offline`,
        { machine_id: machine.id, machine_name: machine.name }
      );
    }
    return machine;
  }

  function stripFileMsg(msg) {
    const { type: _type, request_id: _requestId, ...rest } = msg;
    return rest;
  }

  function assertTerminalAccess(ctx, machineId, terminalId, { requireLive = true } = {}) {
    const owner = workSessions.terminalOwner(machineId, terminalId);
    if (ctx.target === 'main') {
      if (owner) {
        throw new ToolError(
          'terminal_not_in_session',
          `terminal ${terminalId} on machine ${machineId} belongs to a work session, not the main session`
        );
      }
    } else if (owner !== ctx.session.session_id) {
      throw new ToolError(
        'terminal_not_in_session',
        owner
          ? `terminal ${terminalId} on machine ${machineId} belongs to another work session`
          : `terminal ${terminalId} on machine ${machineId} is not part of this work session`
      );
    }
    if (requireLive) {
      const exists = terminals
        .listCached(machineId)
        .some((t) => t.session_id === terminalId);
      if (!exists) {
        throw new ToolError(
          'terminal_not_found',
          `terminal ${terminalId} on machine ${machineId} is not running (it may have exited, been closed, or been lost when the node restarted); check terminal_list`
        );
      }
    }
  }

  function assertBrowserAccess(ctx, machineId) {
    const owner = workSessions.browserOwner(machineId);
    if (ctx.target === 'main') {
      if (owner) {
        throw new ToolError(
          'browser_not_in_session',
          `the browser on machine ${machineId} belongs to a work session, not the main session`
        );
      }
      return;
    }
    if (owner !== ctx.session.session_id) {
      throw new ToolError(
        'browser_not_in_session',
        owner
          ? `the browser on machine ${machineId} belongs to another work session`
          : `this work session has no browser on machine ${machineId}; call browser_launch first`
      );
    }
  }

  function screenshotResult(machineId, msg) {
    const data = typeof msg.data_b64 === 'string' ? msg.data_b64 : '';
    if (!data) {
      throw new ToolError('cdp_error', 'screenshot reply contained no image data');
    }
    const bytes = Buffer.from(data, 'base64').length;
    return {
      __mcp: {
        content: [
          { type: 'image', data, mimeType: 'image/jpeg' },
          {
            type: 'text',
            text: JSON.stringify({
              machine_id: machineId,
              tab_id: msg.tab_id,
              format: msg.format || 'jpeg',
              bytes,
            }),
          },
        ],
        structuredContent: {
          machine_id: machineId,
          tab_id: msg.tab_id,
          format: msg.format || 'jpeg',
          bytes,
        },
      },
    };
  }

  async function executeTool(agent, name, args, ctx) {
    const { session, target } = ctx;
    switch (name) {
      case 'get_work_session':
        return workSessions.getView(session.session_id);

      case 'archive_work_session': {
        const result = await workSessions.archiveSession(session.session_id, 'manual');
        return {
          session: result.session,
          cleanup: result.cleanup,
          cleanup_verified: result.cleanup.every((c) => c.closed && c.verified),
        };
      }

      case 'list_machines':
        return {
          machines: presence.listMachines().map((m) => ({
            machine_id: m.id,
            id: m.id,
            name: m.name,
            online: Boolean(m.online),
            hostname: m.hostname,
            os: m.os,
            last_seen_at: m.lastSeenAt,
          })),
        };

      // ---- files ----
      case 'files_list': {
        const machineId = requireString(args, 'machine_id');
        requireMachineOnline(machineId, ctx.audit);
        const path = requireString(args, 'path');
        const offset = args.offset === undefined ? 0 : requireInt(args, 'offset', { min: 0 });
        const limit = args.limit === undefined ? 100 : requireInt(args, 'limit', { min: 1, max: 1000 });
        const sort = optionalString(args, 'sort') || 'name';
        const order = optionalString(args, 'order') || 'asc';
        const hidden = optionalBool(args, 'hidden') === true;
        const search = optionalString(args, 'search');
        const msg = await files.request(machineId, {
          type: 'file_list',
          path,
          offset,
          limit,
          sort,
          order,
          hidden,
          search,
        });
        workSessions.touchMachine(session.session_id, machineId);
        return stripFileMsg(msg);
      }
      case 'files_stat':
      case 'files_read': {
        const machineId = requireString(args, 'machine_id');
        requireMachineOnline(machineId, ctx.audit);
        const path = requireString(args, 'path');
        const msg = await files.request(machineId, {
          type: name === 'files_stat' ? 'file_stat' : 'file_read',
          path,
        });
        workSessions.touchMachine(session.session_id, machineId);
        return stripFileMsg(msg);
      }
      case 'files_save': {
        const machineId = requireString(args, 'machine_id');
        requireMachineOnline(machineId, ctx.audit);
        const path = requireString(args, 'path');
        const content = args.content;
        if (typeof content !== 'string') {
          throw new ToolError('invalid_request', 'content must be a string');
        }
        const expectedMtime =
          args.expected_mtime_ms === undefined || args.expected_mtime_ms === null
            ? null
            : requireInt(args, 'expected_mtime_ms', { min: 0, max: Number.MAX_SAFE_INTEGER });
        const expectedHash = optionalString(args, 'expected_hash');
        const force = optionalBool(args, 'force') === true;
        const msg = await files.request(machineId, {
          type: 'file_save',
          path,
          content,
          expected_mtime_ms: expectedMtime,
          expected_hash: expectedHash,
          force,
        });
        workSessions.touchMachine(session.session_id, machineId);
        return stripFileMsg(msg);
      }
      case 'files_create': {
        const machineId = requireString(args, 'machine_id');
        requireMachineOnline(machineId, ctx.audit);
        const path = requireString(args, 'path');
        const kind = args.kind === 'folder' || args.kind === 'dir' ? 'folder' : args.kind === 'file' ? 'file' : null;
        if (!kind) throw new ToolError('invalid_request', "kind must be 'file' or 'folder'");
        const msg = await files.request(machineId, { type: 'file_create', path, kind });
        workSessions.touchMachine(session.session_id, machineId);
        return stripFileMsg(msg);
      }
      case 'files_rename': {
        const machineId = requireString(args, 'machine_id');
        requireMachineOnline(machineId, ctx.audit);
        const path = requireString(args, 'path');
        const newName = requireString(args, 'new_name');
        const msg = await files.request(machineId, {
          type: 'file_rename',
          path,
          new_name: newName,
        });
        workSessions.touchMachine(session.session_id, machineId);
        return stripFileMsg(msg);
      }
      case 'files_move':
      case 'files_copy': {
        const machineId = requireString(args, 'machine_id');
        requireMachineOnline(machineId, ctx.audit);
        const src = requireString(args, 'src');
        const dest = requireString(args, 'dest');
        const msg = await files.request(machineId, {
          type: name === 'files_move' ? 'file_move' : 'file_copy',
          src,
          dest,
          ...(name === 'files_copy' ? { recursive: optionalBool(args, 'recursive') === true } : {}),
        });
        workSessions.touchMachine(session.session_id, machineId);
        return stripFileMsg(msg);
      }
      case 'files_delete': {
        const machineId = requireString(args, 'machine_id');
        requireMachineOnline(machineId, ctx.audit);
        const path = requireString(args, 'path');
        if (args.confirm !== true) {
          throw new ToolError('confirmation_required', 'files_delete requires confirm=true');
        }
        const msg = await files.request(machineId, {
          type: 'file_delete',
          path,
          recursive: optionalBool(args, 'recursive') === true,
          confirm: true,
          follow_symlinks: optionalBool(args, 'follow_symlinks') === true,
        });
        workSessions.touchMachine(session.session_id, machineId);
        return stripFileMsg(msg);
      }

      // ---- terminals ----
      case 'terminal_start': {
        if (target === 'main') {
          throw new ToolError('invalid_request', 'terminal_start is only for work sessions');
        }
        const machineId = requireString(args, 'machine_id');
        requireMachineOnline(machineId, ctx.audit);
        const name = optionalString(args, 'name');
        const shell = optionalString(args, 'shell');
        const cols = args.cols === undefined ? 80 : requireInt(args, 'cols', { min: 1, max: 1000 });
        const rows = args.rows === undefined ? 24 : requireInt(args, 'rows', { min: 1, max: 1000 });
        const info = await terminals.createTerminal(machineId, { name, shell, cols, rows });
        workSessions.addResource(session.session_id, 'terminal', machineId, String(info.session_id));
        workSessions.touchMachine(session.session_id, machineId);
        return { machine_id: machineId, terminal_id: info.session_id, terminal: info };
      }
      case 'terminal_list': {
        const machineFilter = optionalString(args, 'machine_id');
        const machines = db
          .prepare('SELECT id, name FROM machines ORDER BY created_at ASC, name ASC')
          .all();
        const out = [];
        if (target === 'main') {
          const owned = workSessions.ownedTerminalIds();
          for (const m of machines) {
            if (machineFilter && m.id !== machineFilter) continue;
            const online = terminals.isOnline(m.id);
            for (const t of terminals.listCached(m.id)) {
              if (owned.has(`${m.id}:${t.session_id}`)) continue;
              out.push({
                machine_id: m.id,
                machine_name: m.name,
                machine_online: online,
                terminal_id: t.session_id,
                ...t,
              });
            }
          }
          return { target: 'main', attach_id: ctx.attach.attach_id, terminals: out };
        }
        const resources = workSessions
          .resourcesFor(session.session_id)
          .filter((r) => r.kind === 'terminal')
          .filter((r) => !machineFilter || r.machine_id === machineFilter);
        for (const r of resources) {
          const m = machines.find((x) => x.id === r.machine_id);
          const cached =
            terminals.listCached(r.machine_id).find((t) => t.session_id === r.terminal_id) || null;
          const base = cached || {
            session_id: r.terminal_id,
            name: '',
            shell: '',
            // Online + missing from the node's terminal_sync means the node
            // restarted and lost it; offline means we simply cannot tell.
            state: terminals.isOnline(r.machine_id) ? 'lost' : 'unknown',
            exit_code: null,
            cols: 0,
            rows: 0,
            created_at_ms: r.created_at,
          };
          out.push({
            machine_id: r.machine_id,
            machine_name: m ? m.name : null,
            machine_online: terminals.isOnline(r.machine_id),
            terminal_id: r.terminal_id,
            ...base,
          });
        }
        return { target: 'session', terminals: out };
      }
      case 'terminal_type': {
        const machineId = requireString(args, 'machine_id');
        requireMachineOnline(machineId, ctx.audit);
        const terminalId = requireInt(args, 'terminal_id');
        if (typeof args.text !== 'string' || args.text.length === 0) {
          throw new ToolError('invalid_request', 'text must be a non-empty string');
        }
        assertTerminalAccess(ctx, machineId, terminalId);
        const res = terminals.sendInput(machineId, terminalId, args.text);
        workSessions.touchMachine(session.session_id, machineId);
        return { ok: true, machine_id: machineId, terminal_id: terminalId, bytes: res.bytes };
      }
      case 'terminal_key': {
        const machineId = requireString(args, 'machine_id');
        requireMachineOnline(machineId, ctx.audit);
        const terminalId = requireInt(args, 'terminal_id');
        const key = requireString(args, 'key');
        if (!isKnownTerminalKey(key)) {
          throw new ToolError('invalid_key', `unknown terminal key: ${key}`);
        }
        assertTerminalAccess(ctx, machineId, terminalId);
        terminals.sendKey(machineId, terminalId, key);
        workSessions.touchMachine(session.session_id, machineId);
        return { ok: true, machine_id: machineId, terminal_id: terminalId, key };
      }
      case 'terminal_read_output': {
        const machineId = requireString(args, 'machine_id');
        requireMachineOnline(machineId, ctx.audit);
        const terminalId = requireInt(args, 'terminal_id');
        const maxBytes =
          args.max_bytes === undefined
            ? 65_536
            : requireInt(args, 'max_bytes', { min: 1, max: 262_144 });
        assertTerminalAccess(ctx, machineId, terminalId);
        const buf = await terminals.readTerminal(machineId, terminalId);
        const truncated = buf.length > maxBytes;
        const slice = truncated ? buf.subarray(buf.length - maxBytes) : buf;
        workSessions.touchMachine(session.session_id, machineId);
        return {
          machine_id: machineId,
          terminal_id: terminalId,
          output: slice.toString('utf8'),
          bytes: buf.length,
          returned_bytes: slice.length,
          truncated,
        };
      }
      case 'terminal_resize': {
        const machineId = requireString(args, 'machine_id');
        requireMachineOnline(machineId, ctx.audit);
        const terminalId = requireInt(args, 'terminal_id');
        const cols = requireInt(args, 'cols', { min: 1, max: 1000 });
        const rows = requireInt(args, 'rows', { min: 1, max: 1000 });
        assertTerminalAccess(ctx, machineId, terminalId);
        terminals.resizeTerminal(machineId, terminalId, cols, rows);
        return { ok: true, machine_id: machineId, terminal_id: terminalId, cols, rows };
      }
      case 'terminal_rename': {
        const machineId = requireString(args, 'machine_id');
        requireMachineOnline(machineId, ctx.audit);
        const terminalId = requireInt(args, 'terminal_id');
        const newName = requireString(args, 'name');
        assertTerminalAccess(ctx, machineId, terminalId);
        const res = await terminals.renameTerminal(machineId, terminalId, newName);
        return { ok: true, machine_id: machineId, terminal_id: terminalId, name: res.name };
      }
      case 'terminal_end': {
        if (target === 'main') {
          throw new ToolError('invalid_request', 'terminal_end cannot end a main-session terminal');
        }
        const machineId = requireString(args, 'machine_id');
        requireMachineOnline(machineId, ctx.audit);
        const terminalId = requireInt(args, 'terminal_id');
        assertTerminalAccess(ctx, machineId, terminalId, { requireLive: false });
        const live = terminals
          .listCached(machineId)
          .some((t) => t.session_id === terminalId);
        if (!live) {
          workSessions.removeResource(session.session_id, 'terminal', machineId, String(terminalId));
          return {
            closed: true,
            verified: true,
            already_gone: true,
            machine_id: machineId,
            terminal_id: terminalId,
          };
        }
        try {
          await terminals.closeTerminal(machineId, terminalId);
        } catch (err) {
          if (err?.code === 'session_not_found') {
            workSessions.removeResource(session.session_id, 'terminal', machineId, String(terminalId));
            return {
              closed: true,
              verified: true,
              already_gone: true,
              machine_id: machineId,
              terminal_id: terminalId,
            };
          }
          throw err;
        }
        workSessions.removeResource(session.session_id, 'terminal', machineId, String(terminalId));
        return { closed: true, verified: true, machine_id: machineId, terminal_id: terminalId };
      }

      // ---- browser ----
      case 'browser_detect': {
        const machineId = requireString(args, 'machine_id');
        requireMachineOnline(machineId, ctx.audit);
        const msg = await browser.request(machineId, { type: 'browser_detect' });
        return { machine_id: machineId, browsers: msg.browsers || [] };
      }
      case 'browser_launch': {
        if (target === 'main') {
          throw new ToolError('invalid_request', 'browser_launch is only for work sessions');
        }
        const machineId = requireString(args, 'machine_id');
        // Serialise launch per machine so two sessions cannot both claim the
        // single browser instance.
        return await withBrowserLaunchLock(machineId, async () => {
          requireMachineOnline(machineId, ctx.audit);
          const browserId = requireString(args, 'browser_id');
          const profileId = optionalString(args, 'profile_id');
          const allowFallback = optionalBool(args, 'allow_fallback') === true;
          const headless = optionalBool(args, 'headless');
          const windowWidth =
            args.window_width === undefined || args.window_width === null
              ? null
              : requireInt(args, 'window_width', { min: 1, max: 16_384 });
          const windowHeight =
            args.window_height === undefined || args.window_height === null
              ? null
              : requireInt(args, 'window_height', { min: 1, max: 16_384 });
          const owner = workSessions.browserOwner(machineId);
          if (owner && owner !== session.session_id) {
            throw new ToolError(
              'browser_not_in_session',
              `the browser on machine ${machineId} belongs to another work session`
            );
          }
          if (owner === session.session_id) {
            throw new ToolError(
              'already_running',
              `this work session already has a browser on machine ${machineId}`
            );
          }
          // A browser already running with no work-session owner belongs to the
          // main session. Launching would be idempotent and hand it to the
          // agent, so refuse: sharing it needs an approved main-session attach.
          const statusMsg = await browser.request(machineId, { type: 'browser_status' });
          const state = statusMsg?.session?.state;
          if (state && state !== 'idle') {
            throw new ToolError(
              'browser_not_in_session',
              `a browser is already running on machine ${machineId} outside this work session (main session); request a main-session attach to share it, or close it first`
            );
          }
          const msg = {
            type: 'browser_launch',
            browser_id: browserId,
            allow_fallback: allowFallback,
          };
          if (profileId) msg.profile_id = profileId;
          if (headless !== null) msg.headless = headless;
          if (windowWidth !== null) msg.window_width = windowWidth;
          if (windowHeight !== null) msg.window_height = windowHeight;
          const reply = await browser.request(machineId, msg);
          workSessions.addResource(session.session_id, 'browser', machineId, 'browser');
          workSessions.touchMachine(session.session_id, machineId);
          return {
            machine_id: machineId,
            owned_by_session: session.session_id,
            session: reply.session,
            audio: false,
          };
        });
      }
      case 'browser_status': {
        const machineId = requireString(args, 'machine_id');
        requireMachineOnline(machineId, ctx.audit);
        assertBrowserAccess(ctx, machineId);
        const msg = await browser.request(machineId, { type: 'browser_status' });
        return { machine_id: machineId, session: msg.session };
      }
      case 'browser_screenshot': {
        const machineId = requireString(args, 'machine_id');
        requireMachineOnline(machineId, ctx.audit);
        assertBrowserAccess(ctx, machineId);
        const tabId = optionalString(args, 'tab_id');
        const msg = await browser.request(machineId, {
          type: 'browser_screenshot',
          ...(tabId ? { tab_id: tabId } : {}),
        });
        return screenshotResult(machineId, msg);
      }
      case 'browser_click': {
        const machineId = requireString(args, 'machine_id');
        requireMachineOnline(machineId, ctx.audit);
        assertBrowserAccess(ctx, machineId);
        const x = requireNumber(args, 'x');
        const y = requireNumber(args, 'y');
        const button = optionalString(args, 'button') || 'left';
        if (!['left', 'right', 'middle'].includes(button)) {
          throw new ToolError('invalid_request', 'button must be left, right or middle');
        }
        const clickCount =
          args.click_count === undefined ? 1 : requireInt(args, 'click_count', { min: 1, max: 3 });
        const modifiers = readModifiers(args);
        const tabId = optionalString(args, 'tab_id');
        await browser.request(machineId, {
          type: 'browser_input',
          ...(tabId ? { tab_id: tabId } : {}),
          event: { kind: 'click', x, y, button, click_count: clickCount, modifiers },
        });
        return { ok: true, machine_id: machineId, action: 'click', x, y };
      }
      case 'browser_type': {
        const machineId = requireString(args, 'machine_id');
        requireMachineOnline(machineId, ctx.audit);
        assertBrowserAccess(ctx, machineId);
        const text = requireString(args, 'text', { allowEmpty: true });
        if (text.length === 0) throw new ToolError('invalid_request', 'text must not be empty');
        const tabId = optionalString(args, 'tab_id');
        await browser.request(machineId, {
          type: 'browser_input',
          ...(tabId ? { tab_id: tabId } : {}),
          event: { kind: 'type', text },
        });
        return { ok: true, machine_id: machineId, action: 'type', bytes: Buffer.byteLength(text, 'utf8') };
      }
      case 'browser_key': {
        const machineId = requireString(args, 'machine_id');
        requireMachineOnline(machineId, ctx.audit);
        assertBrowserAccess(ctx, machineId);
        const key = requireString(args, 'key');
        const modifiers = readModifiers(args);
        const tabId = optionalString(args, 'tab_id');
        await browser.request(machineId, {
          type: 'browser_input',
          ...(tabId ? { tab_id: tabId } : {}),
          event: { kind: 'key', key, modifiers },
        });
        return { ok: true, machine_id: machineId, action: 'key', key };
      }
      case 'browser_scroll': {
        const machineId = requireString(args, 'machine_id');
        requireMachineOnline(machineId, ctx.audit);
        assertBrowserAccess(ctx, machineId);
        const x = requireNumber(args, 'x');
        const y = requireNumber(args, 'y');
        const deltaX = optionalNumber(args, 'delta_x') ?? 0;
        const deltaY = optionalNumber(args, 'delta_y') ?? 0;
        const tabId = optionalString(args, 'tab_id');
        await browser.request(machineId, {
          type: 'browser_input',
          ...(tabId ? { tab_id: tabId } : {}),
          event: { kind: 'scroll', x, y, delta_x: deltaX, delta_y: deltaY, modifiers: [] },
        });
        return { ok: true, machine_id: machineId, action: 'scroll', delta_x: deltaX, delta_y: deltaY };
      }
      case 'browser_tabs': {
        const machineId = requireString(args, 'machine_id');
        requireMachineOnline(machineId, ctx.audit);
        assertBrowserAccess(ctx, machineId);
        const action = requireString(args, 'action');
        if (!['list', 'switch', 'open', 'close'].includes(action)) {
          throw new ToolError('invalid_request', 'action must be list, switch, open or close');
        }
        const tabId = optionalString(args, 'tab_id');
        const url = optionalString(args, 'url');
        if ((action === 'switch' || action === 'close') && !tabId) {
          throw new ToolError('invalid_request', `tab_id is required for ${action}`);
        }
        const msg = { type: 'browser_tabs', action };
        if (tabId) msg.tab_id = tabId;
        if (url) msg.url = url;
        const reply = await browser.request(machineId, msg);
        return {
          machine_id: machineId,
          action,
          tabs: reply.tabs || [],
          active_tab_id: reply.active_tab_id ?? null,
        };
      }
      case 'browser_navigate': {
        const machineId = requireString(args, 'machine_id');
        requireMachineOnline(machineId, ctx.audit);
        assertBrowserAccess(ctx, machineId);
        const action = requireString(args, 'action');
        if (!['goto', 'back', 'forward', 'reload'].includes(action)) {
          throw new ToolError('invalid_request', 'action must be goto, back, forward or reload');
        }
        const url = optionalString(args, 'url');
        const tabId = optionalString(args, 'tab_id');
        if (action === 'goto' && (!url || !url.trim())) {
          throw new ToolError('invalid_request', 'url is required for goto');
        }
        const msg = { type: 'browser_navigate', action };
        if (tabId) msg.tab_id = tabId;
        if (url) msg.url = url;
        const reply = await browser.request(machineId, msg);
        return {
          machine_id: machineId,
          action: reply.action,
          tab_id: reply.tab_id,
          url: reply.url,
          can_go_back: Boolean(reply.can_go_back),
          can_go_forward: Boolean(reply.can_go_forward),
        };
      }
      case 'browser_close': {
        if (target === 'main') {
          throw new ToolError('invalid_request', 'browser_close cannot close the main-session browser');
        }
        const machineId = requireString(args, 'machine_id');
        requireMachineOnline(machineId, ctx.audit);
        assertBrowserAccess(ctx, machineId);
        let reply;
        try {
          reply = await browser.request(machineId, { type: 'browser_close' });
        } catch (err) {
          if (err?.code === 'not_running') {
            workSessions.removeResource(session.session_id, 'browser', machineId, 'browser');
            return {
              machine_id: machineId,
              closed: true,
              verified: true,
              already_gone: true,
              mode: null,
              pid: null,
              message: 'no browser was running',
            };
          }
          throw err;
        }
        workSessions.removeResource(session.session_id, 'browser', machineId, 'browser');
        return {
          machine_id: machineId,
          closed: Boolean(reply.closed),
          verified: Boolean(reply.verified),
          mode: reply.mode ?? null,
          pid: reply.pid ?? null,
          message: reply.message ?? null,
        };
      }

      // ---- main-session attach ----
      case 'main_session_attach_request': {
        const reason = optionalString(args, 'reason');
        const view = workSessions.requestMainAttach(session, { reason });
        return {
          ...view,
          note: "Pending until the user explicitly approves this attach in the panel. No standing grant.",
        };
      }
      case 'main_session_attach_status': {
        const attachId = requireString(args, 'attach_id');
        const row = workSessions.getAttachRow(attachId);
        if (!row || row.work_session_id !== session.session_id) {
          throw new ToolError('attach_not_found', `unknown attach request: ${attachId}`);
        }
        return workSessions.attachView(row);
      }
      case 'main_session_detach': {
        const attachId = requireString(args, 'attach_id');
        const row = workSessions.getAttachRow(attachId);
        if (!row || row.work_session_id !== session.session_id) {
          throw new ToolError('attach_not_found', `unknown attach request: ${attachId}`);
        }
        const view =
          row.status === 'approved'
            ? workSessions.detachAttach(attachId, 'agent_detach')
            : workSessions.attachView(row);
        return { ...view, detached: view.status === 'detached' };
      }

      default:
        throw new ToolError('unknown_tool', `unknown tool: ${name}`);
    }
  }

  async function callTool(agent, name, args) {
    const tool = toolByName.get(name);
    if (!tool) {
      return toolError('unknown_tool', `unknown tool: ${name}`);
    }
    if (!args || typeof args !== 'object' || Array.isArray(args)) {
      return toolError('invalid_arguments', 'arguments must be an object');
    }
    const rawSessionId = typeof args.session_id === 'string' ? args.session_id : null;
    const audit = { machineId: null, workSessionId: rawSessionId };
    let sessionView = null;
    try {
      if (name === 'create_work_session') {
        const created = workSessions.createSession(agent);
        audit.workSessionId = created.session_id;
        workSessions.audit({
          agentTokenId: agent.id,
          agentName: agent.agent_name,
          workSessionId: created.session_id,
          action: 'tool_call',
          tool: name,
          outcome: 'ok',
        });
        return toolOk({
          session_id: created.session_id,
          agent_name: created.agent_name,
          created_at: created.created_at,
          expires_at: created.expires_at,
          ttl_days: WORK_SESSION_TTL_DAYS,
        });
      }

      if (rawSessionId === null || rawSessionId.trim() === '') {
        throw new ToolError(
          'session_id_missing',
          'session_id is required on every tool call after create_work_session; no ambient or default session is allowed'
        );
      }
      const row = workSessions.getRow(rawSessionId.trim());
      if (!row || row.agent_token_id !== agent.id) {
        throw new ToolError(
          'session_id_invalid',
          `unknown work session for this agent: ${rawSessionId}`
        );
      }
      const at = now();
      if (row.archived_at === null && row.expires_at <= at) {
        // Expired sessions can never act: archive and clean up before rejecting.
        await workSessions.archiveSession(row.id, 'expired');
        const after = workSessions.getRow(row.id);
        if (after && after.archive_reason && after.archive_reason !== 'expired') {
          throw new ToolError(
            'session_archived',
            `work session ${row.id} was archived and is read-only history`,
            { session_id: row.id, archived_at: after.archived_at }
          );
        }
        throw new ToolError(
          'session_expired',
          `work session ${row.id} expired at ${new Date(row.expires_at).toISOString()} (14 days after creation); it was archived and its terminals and browsers were ended`,
          { session_id: row.id, expires_at: row.expires_at }
        );
      }
      if (row.archived_at !== null) {
        if (row.archive_reason === 'expired') {
          throw new ToolError(
            'session_expired',
            `work session ${row.id} expired and was archived; it can no longer act`,
            { session_id: row.id, archived_at: row.archived_at }
          );
        }
        throw new ToolError(
          'session_archived',
          `work session ${row.id} was archived and is read-only history`,
          { session_id: row.id, archived_at: row.archived_at }
        );
      }
      sessionView = workSessions.getView(row.id);
      audit.workSessionId = sessionView.session_id;

      let target = 'session';
      if (args.target !== undefined && args.target !== null) {
        if (args.target !== 'session' && args.target !== 'main') {
          throw new ToolError('invalid_request', "target must be 'session' or 'main'");
        }
        target = args.target;
      }
      let attach = null;
      if (target === 'main') {
        if (!MAIN_CAPABLE.has(name)) {
          throw new ToolError('invalid_request', `${name} cannot target the main session`);
        }
        const access = workSessions.checkMainAccess(sessionView, args.main_attach_id);
        if (!access.ok) {
          workSessions.audit({
            agentTokenId: agent.id,
            agentName: agent.agent_name,
            workSessionId: sessionView.session_id,
            action: 'main_attach_use_denied',
            tool: name,
            outcome: 'denied',
            detail: `${access.code}: ${typeof args.main_attach_id === 'string' ? args.main_attach_id : 'none'}`,
          });
          throw new ToolError(access.code, access.message);
        }
        attach = access.attach;
      }
      const ctx = { agent, session: sessionView, target, attach, audit };
      const result = await executeTool(agent, name, args, ctx);
      workSessions.audit({
        agentTokenId: agent.id,
        agentName: agent.agent_name,
        workSessionId: sessionView.session_id,
        action: 'tool_call',
        tool: name,
        machineId: audit.machineId,
        outcome: 'ok',
        detail: target === 'main' ? `target=main attach=${attach.attach_id}` : null,
      });
      return toolOk(result);
    } catch (err) {
      const te = toToolError(err);
      workSessions.audit({
        agentTokenId: agent.id,
        agentName: agent.agent_name,
        workSessionId: audit.workSessionId,
        action: 'tool_call',
        tool: name,
        machineId: audit.machineId,
        outcome: te.code === 'main_attach_denied' || te.code === 'main_attach_pending' ? 'denied' : 'error',
        detail: `${te.code}: ${te.message}`,
      });
      return toolError(te.code, te.message, te.extra);
    }
  }

  async function handleRpc(agent, rpc) {
    if (!rpc || typeof rpc !== 'object' || Array.isArray(rpc)) {
      return {
        jsonrpc: '2.0',
        id: null,
        error: { code: -32600, message: 'Invalid Request' },
      };
    }
    const { id, method, params } = rpc;
    const isNotification = id === undefined;
    if (typeof method !== 'string') {
      if (isNotification) return undefined;
      return { jsonrpc: '2.0', id: id ?? null, error: { code: -32600, message: 'Invalid Request' } };
    }
    if (method.startsWith('notifications/')) {
      return undefined;
    }
    const reply = (result) => ({ jsonrpc: '2.0', id, result });
    const rpcError = (code, message) => ({ jsonrpc: '2.0', id: id ?? null, error: { code, message } });

    switch (method) {
      case 'initialize': {
        const requested = params && typeof params.protocolVersion === 'string' ? params.protocolVersion : null;
        return reply({
          protocolVersion: requested || MCP_PROTOCOL_VERSION,
          capabilities: { tools: { listChanged: false } },
          serverInfo: {
            name: MCP_SERVER_NAME,
            version: MCP_SERVER_VERSION,
            schema_version: MCP_TOOL_SCHEMA_VERSION,
            tool_schema_version: MCP_TOOL_SCHEMA_VERSION,
          },
          instructions:
            'Pilcrow MCP server. Call create_work_session first, then pass session_id on every tool call. Work sessions expire 14 days after creation. Main-session access needs explicit per-attach user approval.',
        });
      }
      case 'ping':
        return reply({});
      case 'tools/list':
        return reply({ tools, schema_version: MCP_TOOL_SCHEMA_VERSION });
      case 'tools/call': {
        if (!params || typeof params !== 'object') {
          return rpcError(-32602, 'Invalid params');
        }
        const name = params.name;
        if (typeof name !== 'string' || !toolByName.has(name)) {
          return rpcError(-32602, `Unknown tool: ${String(name)}`);
        }
        const result = await callTool(agent, name, params.arguments ?? {});
        return reply(result);
      }
      default:
        return rpcError(-32601, `Method not found: ${method}`);
    }
  }

  return { tools, callTool, handleRpc };
}
