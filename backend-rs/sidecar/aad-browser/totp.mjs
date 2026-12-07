// TOTP (RFC 6238) using node:crypto only; port of Python entra_browser.totp_now.
import { createHmac } from 'node:crypto';

const B32_ALPHABET = 'ABCDEFGHIJKLMNOPQRSTUVWXYZ234567';
const DIGESTS = { sha1: 'sha1', sha256: 'sha256', sha512: 'sha512' };

// Lenient percent-decoding like Python's urllib.parse.unquote_plus (parse_qs).
function unquotePlus(value) {
  const s = value.replace(/\+/g, ' ');
  try {
    return decodeURIComponent(s);
  } catch {
    return s.replace(/(%[0-9a-fA-F]{2})+/g, (m) => Buffer.from(m.replace(/%/g, ''), 'hex').toString('utf8'));
  }
}

// Mirrors urllib.parse.parse_qs: first value wins, blank values are dropped.
function parseQuery(uri) {
  let rest = uri;
  const hash = rest.indexOf('#');
  if (hash >= 0) rest = rest.slice(0, hash);
  const q = rest.indexOf('?');
  const out = {};
  if (q < 0) return out;
  for (const part of rest.slice(q + 1).split('&')) {
    const eq = part.indexOf('=');
    if (eq < 0) continue;
    const key = unquotePlus(part.slice(0, eq));
    const val = unquotePlus(part.slice(eq + 1));
    if (val === '') continue;
    if (!(key in out)) out[key] = val;
  }
  return out;
}

function toInt(value, name) {
  const s = String(value).trim();
  if (!/^[+-]?\d+$/.test(s)) throw new Error(`invalid literal for int() (${name}): '${value}'`);
  return parseInt(s, 10);
}

function base32Decode(input) {
  const body = input.replace(/=+$/, '');
  if (body.includes('=')) throw new Error('Incorrect padding');
  let bits = 0;
  let acc = 0;
  const bytes = [];
  for (const ch of body.toUpperCase()) {
    const idx = B32_ALPHABET.indexOf(ch);
    if (idx < 0) throw new Error('Non-base32 digit found');
    acc = (acc << 5) | idx;
    bits += 5;
    if (bits >= 8) {
      bits -= 8;
      bytes.push((acc >>> bits) & 0xff);
    }
    acc &= (1 << bits) - 1;
  }
  return Buffer.from(bytes);
}

/**
 * Current TOTP code for a base32 secret or an otpauth:// URI.
 * @param {string} secretValue base32 secret or otpauth:// URI (secret/digits/period/algorithm)
 * @param {number|Date} [now] Unix time in seconds (Python's ``at``) or a Date; defaults to now
 */
export function totpNow(secretValue, now) {
  let digits = 6;
  let period = 30;
  let algorithm = 'sha1';
  let value = (secretValue || '').trim();
  if (value.toLowerCase().startsWith('otpauth://')) {
    const query = parseQuery(value);
    value = query.secret ?? '';
    digits = query.digits !== undefined ? toInt(query.digits, 'digits') : 6;
    period = query.period !== undefined ? toInt(query.period, 'period') : 30;
    algorithm = (query.algorithm ?? 'SHA1').toLowerCase();
  }
  const cleaned = value.replace(/\s+/g, '').toUpperCase().replace(/=/g, '');
  const key = base32Decode(cleaned);
  let at;
  if (now === undefined || now === null) at = Date.now() / 1000;
  else if (now instanceof Date) at = now.getTime() / 1000;
  else at = Number(now);
  const counter = Math.floor(at / period);
  const digest = DIGESTS[algorithm];
  if (!digest) throw new Error(`unsupported TOTP algorithm: ${algorithm}`);
  const msg = Buffer.alloc(8);
  msg.writeBigUInt64BE(BigInt(counter));
  const mac = createHmac(digest, key).update(msg).digest();
  const offset = mac[mac.length - 1] & 0x0f;
  const code = (mac.readUInt32BE(offset) & 0x7fffffff) % 10 ** digits;
  return String(code).padStart(digits, '0');
}

/** Seconds left in the current TOTP window (Python ``_seconds_left``). */
export function secondsLeft(period = 30) {
  return period - ((Date.now() / 1000) % period);
}
