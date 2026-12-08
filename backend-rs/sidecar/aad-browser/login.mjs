#!/usr/bin/env node
// Headless Entra ID sign-in for the OAuth device-code flow (aad-browser sidecar).
//
// Port of backend/app/services/genaihub/entra_browser.py (DeviceCodeBrowserLogin).
// Headless Chromium/Edge advertises WebAuthn, which makes Entra ID prefer passkeys
// and hang on the native security window. Hiding WebAuthn pushes AAD to its
// passwordless prompt, where we choose "Sign in another way -> Use my password".
// TOTP remains as a fallback when AAD asks for a code.
//
// Protocol (stdio, UTF-8, NDJSON):
//   stdin  line 1: {"verification_uri","user_code","username","password","totp_secret","timeout_s","channel","debug_dir"}
//   stdin  later : {"cmd":"stop"} (or EOF) -> backend already has the token
//   stdout       : {"event":"step",...} | {"event":"done","reason":...} | {"event":"error","code":...,"message":...}
//   stderr       : logs only.  Exit code 0 after done, 1 after error.

import fs from 'node:fs';
import path from 'node:path';
import readline from 'node:readline';
import { totpNow, secondsLeft } from './totp.mjs';

const WEB_AUTHN_OFF_JS = `
(() => {
  try {
    Object.defineProperty(navigator, 'credentials',
      {get: () => undefined, configurable: true});
  } catch (e) {}
  try {
    Object.defineProperty(window, 'PublicKeyCredential',
      {get: () => undefined, configurable: true});
  } catch (e) {}
})();
`;

const DONE_TEXTS = [
  'you have signed in to',
  'you may now close this window',
  'you can now close this window',
];

const INFO_ALERT_HINTS = [
  'authenticator', 'approve', 'enter the number', 'we sent', 'sign-in request',
  'sign in request', 'verification code', 'text message',
];

const PLAYWRIGHT_MISSING_MSG =
  '未找到浏览器自动登录组件（aad-browser sidecar 的 playwright-core），请重新安装 aidbquery 或改用账号密码登录方式';

class AuthError extends Error {
  constructor(code, message) {
    super(message);
    this.code = code;
  }
}

// ----------------------------------------------------------------------------- io
function log(...args) {
  process.stderr.write(`${args.join(' ')}\n`);
}

function emit(obj) {
  return new Promise((resolve) => {
    process.stdout.write(`${JSON.stringify(obj)}\n`, () => resolve());
  });
}

const firstLine = (text) => String(text ?? '').split(/\r?\n/)[0] ?? '';

let stopRequested = false;
const isDone = () => stopRequested;

function readInput() {
  return new Promise((resolve, reject) => {
    const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
    let first = null;
    rl.on('line', (line) => {
      if (first === null) {
        first = line;
        try {
          resolve(JSON.parse(line));
        } catch (exc) {
          reject(new AuthError('CONFIG', `sidecar 输入无效：${firstLine(exc.message).slice(0, 200)}`));
        }
        return;
      }
      const trimmed = line.trim();
      if (!trimmed) return;
      try {
        const msg = JSON.parse(trimmed);
        if (msg && msg.cmd === 'stop') {
          log('aad-browser: stop command received');
          stopRequested = true;
        } else {
          log('aad-browser: ignoring unknown stdin message');
        }
      } catch {
        log('aad-browser: ignoring non-JSON stdin line');
      }
    });
    rl.on('close', () => {
      // EOF is treated as stop.
      stopRequested = true;
      if (first === null) reject(new AuthError('CONFIG', 'sidecar 输入无效：stdin 在首行之前关闭'));
    });
  });
}

function browserChannel(requested) {
  // Explicit field > env override > system Edge on Windows > bundled Chromium.
  let channel = String(requested ?? '').trim().toLowerCase();
  if (!channel) channel = String(process.env.AIDBQUERY_PLAYWRIGHT_CHANNEL ?? '').trim().toLowerCase();
  if (channel === 'chromium' || channel === 'bundled') return null;
  if (channel) return channel;
  return process.platform === 'win32' ? 'msedge' : null;
}

function pageHost(page) {
  try {
    return new URL(page.url()).host;
  } catch {
    return '';
  }
}

// Lenient like Python's urllib.parse.unquote.
function unquote(value) {
  try {
    return decodeURIComponent(value);
  } catch {
    return value.replace(/(%[0-9a-fA-F]{2})+/g, (m) => Buffer.from(m.replace(/%/g, ''), 'hex').toString('utf8'));
  }
}

// Headless Edge can hang in browser.close() on some Windows machines; bound the
// wait so the terminal event is still emitted. Playwright kills the launched
// browser process tree when this process exits.
const BROWSER_CLOSE_TIMEOUT_MS = 10000;

async function closeBrowser(browser) {
  let timer;
  try {
    await Promise.race([
      browser.close(),
      new Promise((resolve) => {
        timer = setTimeout(() => {
          log('aad-browser: browser.close() timed out; exiting anyway');
          resolve();
        }, BROWSER_CLOSE_TIMEOUT_MS);
      }),
    ]);
  } catch {
    // ignore
  } finally {
    clearTimeout(timer);
  }
}

// ----------------------------------------------------------------------------- login
class DeviceCodeBrowserLogin {
  constructor({ username, password, totpSecret = '', timeoutS = 180, debugDir = '' }) {
    this.username = username;
    this.password = password;
    this.totpSecret = totpSecret;
    this.timeoutS = timeoutS;
    this.steps = [];
    this.debugDir = debugDir;
  }

  // -- helpers ------------------------------------------------------------
  async step(page, name, note = '') {
    const host = pageHost(page);
    this.steps.push(name);
    log(`aad-browser: ${name} host=${host}${note ? ` (${note})` : ''}`);
    await emit({ event: 'step', name, host, note });
    if (this.debugDir) {
      try {
        fs.mkdirSync(this.debugDir, { recursive: true });
        const file = path.join(this.debugDir, `${String(this.steps.length).padStart(2, '0')}-${name}.png`);
        await page.screenshot({ path: file });
      } catch {
        // ignore
      }
    }
  }

  static async bodyLower(page, limit = 6000) {
    try {
      const text = await page.innerText('body');
      return Array.from(text).slice(0, limit).join('').toLowerCase();
    } catch {
      return '';
    }
  }

  static async visible(page, selectors) {
    for (const selector of selectors) {
      try {
        const locator = page.locator(selector).first();
        if ((await locator.count()) && (await locator.isVisible())) return selector;
      } catch {
        continue;
      }
    }
    return null;
  }

  static async clickText(page, texts, timeoutMs = 3000) {
    for (const text of texts) {
      try {
        const locator = page.getByText(text, { exact: false });
        const n = Math.min(await locator.count(), 8);
        for (let i = 0; i < n; i += 1) {
          const element = locator.nth(i);
          try {
            if (await element.isVisible()) {
              await element.click({ timeout: timeoutMs });
              await page.waitForTimeout(2000);
              return text;
            }
          } catch {
            continue;
          }
        }
      } catch {
        continue;
      }
    }
    return null;
  }

  static async clickNext(page) {
    for (const selector of ['#idSIButton9', '#idSubmit_SAOTCC_Continue', "input[type='submit']",
      "button[type='submit']"]) {
      try {
        const locator = page.locator(selector).first();
        if ((await locator.count()) && (await locator.isVisible())) {
          await locator.click({ timeout: 5000 });
          return true;
        }
      } catch {
        continue;
      }
    }
    try {
      await page.keyboard.press('Enter');
      return true;
    } catch {
      return false;
    }
  }

  async aadErrorText(page) {
    for (const selector of ['#passwordError', '#usernameError', '#idSpan_SAOTCC_Error',
      '#otcError', "div[role='alert']"]) {
      try {
        const locator = page.locator(selector).first();
        if ((await locator.count()) && (await locator.isVisible())) {
          const text = ((await locator.innerText()) || '').replace(/\u200b/g, '').trim();
          if (!text || text.length >= 300) continue;
          // role=alert is also used for informational MFA prompts.
          if (selector === "div[role='alert']"
            && INFO_ALERT_HINTS.some((k) => text.toLowerCase().includes(k))) continue;
          return text;
        }
      } catch {
        continue;
      }
    }
    return null;
  }

  async handlePasskeyBridge(page) {
    if (page.url().includes('fido/get')) {
      try {
        await page.locator('#idBtn_Back').first().click({ timeout: 5000 });
      } catch {
        // ignore
      }
      await page.waitForTimeout(3000);
      await this.step(page, 'passkey-back');
      return true;
    }
    if (!page.url().includes('bridge/fido')) return false;
    const match = /cancelUrl=([^&]+)/.exec(page.url());
    if (!match) return false;
    await page.goto(unquote(match[1]), { waitUntil: 'domcontentloaded', timeout: 60000 });
    await page.waitForTimeout(3000);
    await this.step(page, 'passkey-bridge-cancelled');
    return true;
  }

  // -- main ---------------------------------------------------------------
  /** Returns the done reason ("device-signed-in" | "token-received"); throws AuthError on failure. */
  async run(verificationUri, userCode, channelField, isDoneFn = () => false) {
    if (!this.username || !this.password) throw new AuthError('CONFIG', '未配置账号或密码');
    let chromium;
    try {
      ({ chromium } = await import('playwright-core'));
    } catch (exc) {
      log(`aad-browser: playwright-core import failed: ${firstLine(exc?.message)}`);
      throw new AuthError('PLAYWRIGHT_MISSING', PLAYWRIGHT_MISSING_MSG);
    }

    // A fresh (incognito) context per run: never reuses the user's browser
    // profile/cookies and leaves nothing behind on disk.
    const channel = browserChannel(channelField);
    let browser;
    try {
      browser = await chromium.launch(channel ? { headless: true, channel } : { headless: true });
    } catch (exc) {
      throw new AuthError(
        'BROWSER_MISSING',
        `无法启动浏览器（channel=${channel || 'chromium'}）：${firstLine(exc?.message).slice(0, 200)}`,
      );
    }
    try {
      const context = await browser.newContext({ locale: 'en-US', viewport: { width: 1280, height: 900 } });
      await context.addInitScript(WEB_AUTHN_OFF_JS);
      const page = await context.newPage();
      return await this.drive(page, verificationUri, userCode, isDoneFn);
    } finally {
      await closeBrowser(browser);
    }
  }

  async drive(page, verificationUri, userCode, isDoneFn) {
    const D = DeviceCodeBrowserLogin;
    await page.goto(verificationUri, { waitUntil: 'domcontentloaded', timeout: 60000 });
    await page.waitForTimeout(1500);
    await this.step(page, 'landing');

    const deadline = Date.now() + this.timeoutS * 1000;
    let codeEntered = false;
    let emailFilled = 0;
    let passwordFilled = 0;
    let totpAttempts = 0;
    let fallbackClicks = 0;
    let continueClicks = 0;
    let routeClicks = 0;
    let codeClicks = 0;
    let approveClicks = 0;
    let idleLoops = 0;

    while (Date.now() < deadline) {
      if (isDoneFn()) {
        await this.step(page, 'token-received');
        return 'token-received';
      }
      const body = await D.bodyLower(page);
      if (DONE_TEXTS.some((t) => body.includes(t))) {
        await this.step(page, 'device-signed-in');
        return 'device-signed-in';
      }

      if (page.url().includes('bridge/fido') || page.url().includes('fido/get')) {
        if (!(await this.handlePasskeyBridge(page))) {
          throw new AuthError('PASSKEY_REQUIRED', 'Entra ID 要求使用 passkey（FIDO2），没有提供密码/TOTP 方式');
        }
        continue;
      }

      const error = await this.aadErrorText(page);
      if (error) {
        await this.step(page, 'aad-error', error);
        if (!emailFilled && !passwordFilled) {
          throw new AuthError('DEVICE_CODE', `Device code 无效或已过期：${error}`);
        }
        if (totpAttempts) throw new AuthError('TOTP_REJECTED', `验证码被拒绝：${error}`);
        throw new AuthError('CREDENTIALS', `Entra ID 报错：${error}`);
      }

      // 1. device code entry
      const otc = await D.visible(page, ['#otc', "input[name='otc']"]);
      if (otc && !codeEntered) {
        await page.fill(otc, userCode);
        await D.clickNext(page);
        codeEntered = true;
        await page.waitForTimeout(2500);
        await this.step(page, 'code-entered');
        continue;
      }

      // 2. account picker (cached sessions are never present, but be safe)
      if (body.includes('pick an account')) {
        if (!(await D.clickText(page, ['Use another account']))) {
          await D.clickText(page, [this.username]);
        }
        continue;
      }

      // 3. email — AAD keeps a "visible" password input in the DOM on the
      // email page, so key off the email box being empty, not the password box.
      const email = await D.visible(page, ['#i0116', "input[name='loginfmt']", "input[type='email']"]);
      let emailEmpty = false;
      if (email) {
        try {
          emailEmpty = !((await page.locator(email).first().inputValue()) || '').trim();
        } catch {
          emailEmpty = false;
        }
      }
      if (email && emailEmpty) {
        if (emailFilled >= 3) throw new AuthError('AAD_LAYOUT', '多次填写邮箱后仍停留在邮箱页');
        await page.fill(email, this.username);
        await D.clickNext(page);
        emailFilled += 1;
        await page.waitForTimeout(2500);
        await this.step(page, 'email');
        continue;
      }

      // 4. password — checked before the passwordless route because the
      // password page also carries a "Sign in another way" link.
      const pwd = await D.visible(page, ['#i0118', "input[name='passwd']", "input[type='password']"]);
      if (pwd) {
        if (passwordFilled >= 2) throw new AuthError('CREDENTIALS', '密码提交后仍停留在密码页');
        await page.fill(pwd, this.password);
        await D.clickNext(page);
        passwordFilled += 1;
        await page.waitForTimeout(3000);
        await this.step(page, 'password');
        continue;
      }

      // 5. passwordless prompt (before the password) -> password route
      if (!passwordFilled && routeClicks < 3
        && (body.includes('choose a way to sign in') || body.includes('sign in another way'))) {
        routeClicks += 1;
        if (!body.includes('choose a way to sign in')) {
          await D.clickText(page, ['Sign in another way', 'Other ways to sign in']);
        }
        if (await D.clickText(page, ['Use my password', 'Use your password', 'Use a password'])) {
          await this.step(page, 'password-route');
          continue;
        }
      }

      // 5b. MFA method list after the password: prefer the verification code
      if (passwordFilled && this.totpSecret && totpAttempts === 0 && codeClicks < 3) {
        const hit = await D.clickText(page, ['Use a verification code',
          'Use verification code from mobile app']);
        if (hit) {
          codeClicks += 1;
          await this.step(page, 'verify-method-code');
          continue;
        }
      }

      // 6. TOTP code
      const codeInput = await D.visible(page, ['#idTxtBx_SAOTCC_OTC',
        "input[autocomplete='one-time-code']"]);
      if (codeInput && codeEntered) {
        if (!this.totpSecret) throw new AuthError('TOTP_MISSING', 'Entra ID 要求输入验证码，但未配置 TOTP 密钥');
        if (totpAttempts >= 3) throw new AuthError('TOTP_REJECTED', 'TOTP 验证码连续 3 次被拒绝');
        if (totpAttempts && secondsLeft() < 5) {
          await page.waitForTimeout(Math.trunc(secondsLeft() * 1000) + 1500);
        }
        await page.fill(codeInput, totpNow(this.totpSecret));
        await D.clickNext(page);
        totpAttempts += 1;
        await page.waitForTimeout(3000);
        await this.step(page, `totp-${totpAttempts}`);
        continue;
      }

      // 7. push / number matching -> try to fall back to verification code
      if (['approve sign in request', 'approve sign-in request', 'enter the number shown',
        'number matching', 'approve the request', "request wasn't sent"].some((k) => body.includes(k))) {
        if (fallbackClicks < 3) {
          fallbackClicks += 1;
          const hit = await D.clickText(page, [
            "I can't use my Microsoft Authenticator app right now",
            "I can't use my authenticator app right now",
            'Use a verification code',
            'Sign in another way',
            'I want to use a different verification option',
          ]);
          await this.step(page, 'mfa-fallback', hit === null ? 'None' : hit);
          continue;
        }
        if (passwordFilled) {
          throw new AuthError(
            'NUMBER_MATCHING',
            'Entra ID 要求 Authenticator 推送/数字匹配，TOTP 无法满足；请在手机上批准或调整账号默认验证方式',
          );
        }
      }

      if (body.includes('more information required')) {
        throw new AuthError('MFA_SETUP', '账号需要先完成 MFA 设置（More information required）');
      }

      // Device-code anti-phishing page. The request was started by this
      // app for this user, so approve it. The focused default button is
      // "This wasn't me" — never press Enter / #idSIButton9 here.
      if (body.includes('approve sign-in on another device') || body.includes('approve sign in on another device')) {
        if (approveClicks >= 3) throw new AuthError('AAD_LAYOUT', '多次点击 Approve 后仍停留在确认页');
        approveClicks += 1;
        try {
          await page.getByRole('button', { name: /^\s*approve\s*$/i }).first().click({ timeout: 5000 });
        } catch {
          throw new AuthError('AAD_LAYOUT', '设备登录确认页未找到 Approve 按钮');
        }
        await page.waitForTimeout(3000);
        await this.step(page, 'device-approve');
        continue;
      }

      // 8. verification method picker
      if (body.includes('verify your identity') && this.totpSecret) {
        if (await D.clickText(page, ['Use a verification code', 'verification code'])) {
          await this.step(page, 'verify-method-code');
          continue;
        }
      }

      // 9. "Are you trying to sign in to ...?" / stay signed in / consent
      if (body.includes('are you trying to sign in') || body.includes('stay signed in')
        || body.includes('permissions requested')) {
        if (continueClicks >= 5) throw new AuthError('AAD_LAYOUT', '确认页反复出现，登录未完成');
        if (!(await D.clickNext(page))) {
          await D.clickText(page, ['Continue', 'Yes', 'Accept']);
        }
        continueClicks += 1;
        await page.waitForTimeout(2500);
        await this.step(page, 'confirm');
        continue;
      }

      idleLoops += 1;
      if (this.debugDir && idleLoops % 20 === 0) await this.step(page, 'waiting');
      await page.waitForTimeout(700);
    }

    const last = this.steps.length ? this.steps[this.steps.length - 1] : '-';
    throw new AuthError('TIMEOUT', `浏览器登录在 ${this.timeoutS} 秒内未完成（最后步骤：${last}）`);
  }
}

// ----------------------------------------------------------------------------- entry
async function main() {
  const input = await readInput();
  const str = (v) => (v === null || v === undefined ? '' : String(v));
  const timeoutRaw = Number(input.timeout_s);
  const login = new DeviceCodeBrowserLogin({
    username: str(input.username),
    password: str(input.password),
    totpSecret: str(input.totp_secret),
    timeoutS: Number.isFinite(timeoutRaw) && timeoutRaw > 0 ? timeoutRaw : 180,
    debugDir: str(input.debug_dir).trim() || str(process.env.AIDBQUERY_AAD_DEBUG_DIR).trim(),
  });
  return login.run(str(input.verification_uri), str(input.user_code), input.channel, isDone);
}

async function finish(event, code) {
  await emit(event);
  process.exit(code);
}

main().then(
  (reason) => finish({ event: 'done', reason }, 0),
  (exc) => {
    if (exc instanceof AuthError) {
      log(`aad-browser: failed code=${exc.code}`);
      return finish({ event: 'error', code: exc.code, message: exc.message }, 1);
    }
    log(`aad-browser: unexpected error: ${exc?.stack || exc}`);
    return finish({
      event: 'error',
      code: 'BROWSER_ERROR',
      message: `浏览器自动登录出错：${firstLine(exc?.message ?? exc).slice(0, 300)}`,
    }, 1);
  },
);
