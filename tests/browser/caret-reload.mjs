// A reload after the file changed on disk: when the caret cannot be placed,
// the status line keeps the caret-gone message instead of saying "Reloaded".
// A reload that does place the caret stays quiet.
import { start } from './harness.mjs';

const gone = 'The text around the caret is gone: click where you want to type';
const raw = 'Hello brave new world.\n\nSecond paragraph here.\n';
const replaced = 'Everything changed.\n\nOther words now.\n';
const { page, ok, finish } = await start({ files: { '/d/a.md': raw } });
const spot = (text, where = 'mid') => page.evaluate(([text, where]) => {
  const walk = document.createTreeWalker(document.querySelector('#markdown'), NodeFilter.SHOW_TEXT);
  let node;
  while (walk.nextNode()) if (walk.currentNode.textContent.includes(text)) { node = walk.currentNode; break; }
  const at = node.textContent.indexOf(text);
  const range = document.createRange();
  range.setStart(node, at);
  range.setEnd(node, at + text.length);
  const box = range.getBoundingClientRect();
  const x = where === 'end' ? box.right - 1 : where === 'start' ? box.left + 1 : box.left + box.width / 2;
  return { x, y: box.top + box.height / 2 };
}, [text, where]);
const status = () => page.evaluate(() => {
  const s = document.getElementById('status');
  return { text: s.textContent, error: s.classList.contains('error'), on: s.classList.contains('on') };
});
const change = (text, revision) => page.evaluate(([text, revision]) => {
  window.__files['/d/a.md'] = text;
  return window.__emit('file-changed', { path: '/d/a.md', kind: 'changed', revision });
}, [text, revision]);

{
  // The caret sits at the end of a word that the next version of the file no longer has.
  const p = await spot('brave', 'end');
  await page.mouse.click(p.x, p.y);
  await page.waitForTimeout(150);
  await change(replaced, 9);
  await page.waitForTimeout(200);
  const shown = await page.textContent('#markdown');
  ok(shown.includes('Everything changed.'), `The file on disk is shown after the reload (${JSON.stringify(shown.trim())})`);
  const lost = await status();
  ok(lost.text === gone && lost.on && lost.error, `The caret-gone message stays after the reload (${JSON.stringify(lost)})`);
  ok(!lost.text.includes('Reloaded'), 'and is not overwritten by Reloaded');
}

{
  // The caret's own text survives the change, so it is placed again and the reload stays quiet.
  const p = await spot('Other words', 'end');
  await page.mouse.click(p.x, p.y);
  await page.waitForTimeout(150);
  await change(`${replaced}\nOne more line.\n`, 10);
  await page.waitForTimeout(200);
  const again = await status();
  ok(!again.text && !again.error && !again.on, `A reload that puts the caret back stays quiet (${JSON.stringify(again)})`);
  ok((await page.textContent('#markdown')).includes('One more line.'), 'and shows the newest text');
}

{
  // The words survive in source, but a code span cannot take the editing caret.
  const p = await spot('Other words', 'end');
  await page.mouse.click(p.x, p.y);
  await change({
    raw: '`Other words now.`\n',
    html: '<p><span class="src" data-line="1"></span><code>Other words now.</code></p>',
  }, 11);
  const blocked = await status();
  ok(blocked.error && blocked.on && blocked.text.includes('caret could not be placed'),
    'A caret that moved into code is reported');
  await change(replaced, 12);
  const recovered = await status();
  ok(!recovered.text && !recovered.error && !recovered.on,
    'A successful reload clears the old caret placement error');
}

{
  // A second load starts while the reload is still reading the reviews: the
  // first load is superseded, so its handler must not say "Reloaded" over the
  // caret-gone message the first load set.
  const p = await spot('Other words', 'end');
  await page.mouse.click(p.x, p.y);
  await page.waitForTimeout(150);
  await page.evaluate(() => { window.__reviewsDelay = 600; });
  await page.evaluate(([text, revision]) => {
    window.__files['/d/a.md'] = text;
    window.__firstReload = window.__emit('file-changed', { path: '/d/a.md', kind: 'changed', revision });
  }, ['Brand new words now.\n\nNothing carried over.\n', 13]);
  await page.waitForFunction(() => document.getElementById('status')?.textContent === 'The text around the caret is gone: click where you want to type');
  await page.waitForTimeout(100);
  // A caption change reloads the same file without touching the status line.
  await page.evaluate(() => document.getElementById('setFigCaption')?.dispatchEvent(new Event('change')));
  await page.evaluate(() => window.__firstReload);
  await page.waitForTimeout(200);
  const still = await status();
  ok(still.text === gone && still.on && still.error, `A superseded reload does not overwrite the caret-gone message (${JSON.stringify(still)})`);
  ok((await page.textContent('#markdown')).includes('Brand new words now.'), 'and shows the newest text');
}

await finish();
