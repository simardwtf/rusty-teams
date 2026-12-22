import { sleep } from './page.mjs';
export const EMAIL = 'owner@example.test';
export const PASS = 'Gate-throwaway-Pw-2026!x';
export const inputs = (g) => g.ev(`JSON.stringify([...document.querySelectorAll('input,select,button,a,textarea')].filter(e=>e.getBoundingClientRect().width>0).map(e=>e.tagName+':'+(e.type||'')+':'+(e.name||e.id||'')+':'+(e.innerText||e.placeholder||e.getAttribute('aria-label')||'').trim().slice(0,30)))`);
export async function register(g) {
  await g.goto('https://vault.example.test/#/signup');
  await g.fill('input[type=email]', EMAIL);
  await g.fill('input[id$=input_name]', 'Gate Owner');
  await g.click({ text: '^Continue$', tag: 'button' });
  await g.wait('input[type=password]');
  await sleep(500);
}
export async function createAccount(g) {
  await register(g);
  await g.fill('#input-password-form_new-password', PASS);
  await g.fill('#input-password-form_new-password-confirm', PASS);
  await g.click("#input-password-form_check-for-breaches");
  await g.click({ text: '^Create account$', tag: 'button' });
  await g.click({ text: '^Add it later$' }, 30000);
  await g.click({ text: '^Skip to web app$' }, 15000);
  await g.wait({ text: 'All vaults' }, 30000);
  await dismissWelcome(g);
}
export async function dismissWelcome(g) {
  if (await g.rect({ text: '^Skip$', tag: 'button' })) { await g.click({ text: '^Skip$', tag: 'button' }); await sleep(400); }
}
export async function login(g, code) {
  await g.goto('https://vault.example.test/#/login');
  await g.fill('input[type=email]', EMAIL);
  await g.click({ text: '^Continue$', tag: 'button' });
  await g.fill('input[type=password]', PASS);
  await g.click({ text: '^Log in$', tag: 'button' });
  if (code) {
    await g.wait('input[type=text],input[type=number]', 15000);
    await sleep(500);
    await g.fill('input[type=text]', await code());
    await g.click({ text: '^Continue logging in$', tag: 'button' });
    await g.wait({ text: 'All vaults' }, 30000); await dismissWelcome(g);
  }
}

// Reuse the saved profile and fixture state: open the vault, unlock/log in if asked to.
export async function ensureVault(g) {
  await g.goto('https://vault.example.test/#/vault');
  for (let i = 0; i < 60; i++) {
    if (await g.rect({ text: 'All vaults' })) { await dismissWelcome(g); return; }
    if (await g.rect('input[type=email]')) { await login(g); await sleep(500); }
    else if (await g.rect('#input-password-form_new-password')) break;
    await sleep(500);
  }
  await g.wait({ text: 'All vaults' }, 30000);
}
