/** Panel <-> node WebSocket protocol version. Major must match exactly. */
export const PROTOCOL_VERSION = '1.0';

export function protocolMajor(version) {
  if (typeof version !== 'string') return null;
  const trimmed = version.trim();
  if (!trimmed) return null;
  const major = trimmed.split('.')[0];
  return /^\d+$/.test(major) ? major : null;
}

export function isProtocolCompatible(version, supported = PROTOCOL_VERSION) {
  const a = protocolMajor(version);
  const b = protocolMajor(supported);
  return a !== null && a === b;
}

export function protocolMismatchMessage(peerVersion, supported = PROTOCOL_VERSION) {
  const got = peerVersion === undefined || peerVersion === null || peerVersion === '' ? 'none' : String(peerVersion);
  return `protocol_version_mismatch: panel supports ${supported} (major ${protocolMajor(supported)}), peer offered ${got}. Upgrade panel and node so protocol majors match.`;
}
