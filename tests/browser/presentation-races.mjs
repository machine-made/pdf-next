// Writes begun by an action before F5 must not resume new work over a slide.
import { start } from './harness.mjs';

const raw = 'Hello brave new world.\n\nSecond paragraph here.\n';
let failures = 0;
let pageErrors = 0;
const check = (session, condition, message) => {
  if (!session.ok(condition, message)) failures += 1;
};
const wait = (page, ms) => page.waitForTimeout(ms);
const writes = (page) => page.evaluate(() => window.__calls.filter(([cmd]) => cmd === 'edit_markdown').length);
const presenting = (page) => page.evaluate(() => document.body.classList.contains('presenting'));
const point = (page, word) => page.evaluate((word) => {
  const node = [...document.querySelector('#markdown p').childNodes].find((n) => n.textContent.includes(word));
  const range = document.createRange();
  range.setStart(node, node.textContent.indexOf(word) + word.length);
  range.collapse(true);
  const box = range.getBoundingClientRect();
  return { x: box.left + 1, y: box.top + box.height / 2 };
}, word);

// A refused save queued behind a failing write must not reopen Edit over the slide.
{
  const s = await start({ files: { '/d/a.md': raw } });
  const { page, selectText } = s;
  const at = await point(page, 'brave');
  await page.mouse.click(at.x, at.y);
  await wait(page, 100);
  await page.evaluate(() => { window.__editDelay = 600; window.__throwOnce = 'disk error'; });
  await page.keyboard.press('x');
  await selectText('#markdown', 'Second paragraph here.');
  await page.keyboard.press('Control+e');
  await page.fill('#editText', 'Changed paragraph.');
  await page.click('#editSave');
  await page.keyboard.press('F5');
  await wait(page, 1100);
  check(s, await presenting(page) && await page.$eval('#editBox', (box) => box.hidden) && await writes(page) === 1,
    'A dropped Edit save does not reopen its box over a slide');
  await s.close();
  pageErrors += s.errors.length;
}

// A grouped undo has multiple inverse steps. F5 between them must stop the rest.
{
  const s = await start({ files: { '/d/a.md': raw } });
  const { page } = s;
  const at = await point(page, 'brave');
  await page.mouse.click(at.x, at.y);
  await wait(page, 100);
  await page.keyboard.press('x');
  await wait(page, 150);
  await page.keyboard.press('y');
  await wait(page, 150);
  const before = await writes(page);
  await page.evaluate(() => { window.__editDelay = 700; });
  await page.keyboard.press('Control+z');
  await page.waitForFunction((n) => window.__calls.filter(([cmd]) => cmd === 'edit_markdown').length > n, before);
  await page.evaluate(() => { window.__fullscreenDelay = 1000; });
  await page.keyboard.press('F5');
  await wait(page, 1600);
  check(s, before === 2 && await presenting(page) && await writes(page) === before + 1,
    `An undo started before F5 stops after its running inverse (${before} before, ${await writes(page)} after)`);
  await page.keyboard.press('Escape');
  await wait(page, 300);
  await page.keyboard.press('Control+z');
  await wait(page, 850);
  check(s, await writes(page) === before + 2 && await page.evaluate(() => window.__files['/d/a.md']) === raw,
    'The remaining inverse step can be undone after Esc');
  await s.close();
  pageErrors += s.errors.length;
}

// Trash planning is asynchronous. F5 while it waits must cancel the confirmation.
{
  const s = await start({ files: { '/d/a.md': raw } });
  const { page } = s;
  let dialogs = 0;
  page.on('dialog', (dialog) => { dialogs += 1; void dialog.accept(); });
  await page.evaluate(() => { window.__trashDelay = 700; getSelection().removeAllRanges(); document.activeElement?.blur(); });
  await page.keyboard.press('Delete');
  await page.waitForFunction(() => window.__calls.some(([cmd]) => cmd === 'trash_plan'));
  await page.keyboard.press('F5');
  await wait(page, 1000);
  const calls = await page.evaluate(() => window.__calls.map(([cmd]) => cmd));
  check(s, await presenting(page) && calls.includes('trash_plan') && !calls.includes('trash_document') && dialogs === 0,
    `Trash planned before F5 never confirms or executes (${dialogs} dialogs)`);
  await s.close();
  pageErrors += s.errors.length;
}

// A note opened while F5 waits on fullscreen must not write a review sidecar.
{
  const s = await start({ files: { '/d/a.md': raw } });
  const { page, selectText } = s;
  await page.evaluate(() => { window.__fullscreenDelay = 1500; });
  await page.keyboard.press('F5');
  await wait(page, 200);
  await selectText('#markdown', 'brave');
  await page.keyboard.press('Control+Shift+N');
  const boxOpen = await page.$eval('#noteBox', (box) => !box.hidden);
  if (boxOpen) {
    await page.selectOption('#noteAction', 'check');
    await page.click('#noteSave');
  }
  await wait(page, 1600);
  const saves = await page.evaluate(() => window.__calls.filter(([cmd]) => cmd === 'append_review').length);
  check(s, await presenting(page) && !boxOpen && saves === 0,
    `A note cannot open or save during F5 startup (${boxOpen} open, ${saves} saves)`);
  await s.close();
  pageErrors += s.errors.length;
}

// A review heal queued by a previous paint must not write the sidecar after F5.
{
  const s = await start({ files: { '/d/a.md': raw } });
  const { page, selectText } = s;
  await selectText('#markdown', 'brave');
  await page.keyboard.press('Control+Shift+N');
  await page.selectOption('#noteAction', 'check');
  await page.click('#noteSave');
  await wait(page, 550);
  await page.evaluate(() => {
    window.__calls.length = 0;
    window.__files['/d/a.md'] = `A new paragraph.\n\n${window.__files['/d/a.md']}`;
    window.__emit('file-changed', { path: '/d/a.md', kind: 'changed', revision: 7 });
  });
  await page.waitForFunction(() => document.querySelector('#markdown')?.textContent.includes('A new paragraph.'));
  await page.keyboard.press('F5');
  await wait(page, 750);
  const patches = await page.evaluate(() => window.__calls.filter(([cmd]) => cmd === 'patch_review').length);
  check(s, await presenting(page) && patches === 0, `Review heal scheduled before F5 does not write on a slide (${patches} patches)`);
  await page.keyboard.press('Escape');
  await wait(page, 600);
  const healed = await page.evaluate(() => window.__calls.filter(([cmd]) => cmd === 'patch_review').length);
  check(s, healed === 1, `The deferred review heal runs after Esc (${healed} patches)`);
  if (process.env.PRESENTATION_RACES_INJECT_PAGE_ERROR === '1') {
    await page.evaluate(() => setTimeout(() => { throw new Error('injected page error'); }, 0));
    await wait(page, 50);
  }
  await s.close();
  pageErrors += s.errors.length;
}
if (pageErrors) console.log(`page errors: ${pageErrors}`);
process.exitCode = failures || pageErrors ? 1 : 0;
