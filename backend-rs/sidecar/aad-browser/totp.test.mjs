import { test } from 'node:test';
import assert from 'node:assert/strict';
import { totpNow } from './totp.mjs';

const SHA1_KEY = 'GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ';
const SHA256_KEY = 'GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQGEZA====';
const SHA512_KEY =
  'GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQGEZDGNA=';

// RFC 6238 Appendix B.
const RFC_VECTORS = [
  [59, '94287082', '46119246', '90693936'],
  [1111111109, '07081804', '68084774', '25091201'],
  [1111111111, '14050471', '67062674', '99943326'],
  [1234567890, '89005924', '91819424', '93441116'],
  [2000000000, '69279037', '90698825', '38618901'],
  [20000000000, '65353130', '77737706', '47863826'],
];

const uri = (key, algo) => `otpauth://totp/RFC:test?secret=${key}&digits=8&algorithm=${algo}`;

test('RFC 6238 vectors (SHA1/SHA256/SHA512, 8 digits)', () => {
  for (const [t, sha1, sha256, sha512] of RFC_VECTORS) {
    assert.equal(totpNow(uri(SHA1_KEY, 'SHA1'), t), sha1, `sha1 @${t}`);
    assert.equal(totpNow(uri(SHA256_KEY, 'SHA256'), t), sha256, `sha256 @${t}`);
    assert.equal(totpNow(uri(SHA512_KEY, 'SHA512'), t), sha512, `sha512 @${t}`);
  }
});

test('RFC 6238 SHA1 vector via plain base32 secret (6 digits)', () => {
  assert.equal(totpNow(SHA1_KEY, 59), '287082');
});

// Generated with backend/app/services/genaihub/entra_browser.py totp_now.
const PYTHON_VECTORS = [
  ['JBSWY3DPEHPK3PXP', 1700000000, '324550'],
  ['jbsw y3dp ehpk 3pxp', 1700000031.7, '367665'],
  ['otpauth://totp/Acme:alice?secret=JBSWY3DPEHPK3PXP&issuer=Acme&algorithm=SHA256&digits=8&period=60', 1765108800, '85474148'],
  ['otpauth://totp/X?secret=GEZDGNBVGY3TQOJQ&algorithm=SHA512&digits=7&period=45', 1234567890, '8900261'],
  ['otpauth://totp/X?secret=MFRGGZDFMZTWQ2LK%3D%3D&digits=', 999999999, '140480'],
];

test('matches Python totp_now', () => {
  for (const [secret, t, expected] of PYTHON_VECTORS) {
    assert.equal(totpNow(secret, t), expected, `${secret} @${t}`);
  }
});

test('accepts Date and defaults to current time', () => {
  assert.equal(totpNow('JBSWY3DPEHPK3PXP', new Date(1700000000 * 1000)), '324550');
  assert.match(totpNow('JBSWY3DPEHPK3PXP'), /^\d{6}$/);
});

test('rejects unsupported algorithm and bad base32', () => {
  assert.throws(() => totpNow('otpauth://totp/X?secret=JBSWY3DPEHPK3PXP&algorithm=MD5', 0));
  assert.throws(() => totpNow('JBSWY3DP1', 0));
});
