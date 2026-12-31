// Usage: node tools/update_pdfjs.mjs path/to/pdfjs-dist-6.5.438.tgz
// Verify the complete archive before extraction. Every transformation must
// match once, including on minified input. Stage everything before replacing it.
import { createHash } from 'node:crypto';
import { execFileSync } from 'node:child_process';
import { mkdtempSync, readFileSync, readdirSync, renameSync, rmSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';

const version = '6.5.438';
const integrity = 'sha512-vg8Pw1x+AFKy4AMDvhuWl5cOYV8d698UoEANoFFhc79hqXDnZQqnOXoxw3HG907WHOg1JYOvLhP756boddFxpA==';
const archive = readFileSync(process.argv[2]);
if ('sha512-' + createHash('sha512').update(archive).digest('base64') !== integrity) {
  throw Error('Unexpected pdfjs-dist archive');
}
const temp = mkdtempSync('src/vendor/.pdfjs-');
const dir = join(temp, 'package');
let keepBackup = false;
const read = (file) => readFileSync(join(dir, file), 'utf8');
const write = (file, value) => writeFileSync(join(dir, file), value);
function once(source, target, replacement) {
  const first = source.indexOf(target);
  if (first < 0 || first !== source.lastIndexOf(target)) throw Error('PDF.js patch drift: ' + target);
  return source.replace(target, () => replacement);
}

function worker(source) {
  const patch = (target, replacement) => { source = once(source, target, replacement); };
  const after = (target, code) => patch(target, target + code);
  const snippet = (name) => readFileSync(new URL('./pdfjs/' + name + '.inc', import.meta.url), 'utf8');
  const decode = 'class DecodeStream extends BaseStream{';
  patch(decode, '\n' + snippet('budget') + decode);
  after('constructor(e){super();this._rawMinBufferLength=e||0;',
    'if(activeDecodedStreamBudget)this._decodedStreamBudget=activeDecodedStreamBudget;');
  patch('this.minBufferLength<e;', 'this.minBufferLength<Math.min(e,MAX_DECODED_STREAM_BYTES);');
  const start = source.indexOf('ensureBuffer(e){', source.indexOf(decode));
  const end = source.indexOf('getByte(){', start);
  const native = source.indexOf('async asyncGetBytesFromDecompressionStream(e){');
  const reset = source.indexOf('reset(){this.pos=0}', native);
  if (!(0 < start && start < end && end < native && native < reset &&
      reset < source.indexOf('class StreamsSequenceStream'))) throw Error('DecodeStream changed');
  patch(source.slice(native, reset), '');
  patch(source.slice(start, end), '\n' + snippet('buffers'));
  after('super(a);this.streams=e;this._onError=t',
    ';this._decodedStreamBudget=activeDecodedStreamBudget||e[0]?.dict?.xref?.decodedStreamBudget;');
  after('if(t<=e.ringBufferSize)return;', 'e.reserveDecodedBytes?.(t+37);');
  after('function decode(e,t){let a=new State;', 'a.reserveDecodedBytes=t?.reserveDecodedBytes;');
  after('let n=0,s=[];for(;;){', 'a.reserveDecodedBytes?.(n+16384,16384);');
  after('function closeInput(e){e.input=new InputStream(new Int8Array(0))}(a);',
    'a.reserveDecodedBytes?.(n);');
  patch('Ka(new Int8Array(e.buffer,e.byteOffset,e.length))',
    'Ka(new Int8Array(e.buffer,e.byteOffset,e.length),{reserveDecodedBytes:this.reserveDecodedBytes.bind(this)})');
  after('makeFilter(e,t,a,n,s=null){',
    'if(e.isImageStream)throw new FormatError("Image filters must be the final decoding layer");');
  // FlateStream recovers from malformed PDFs. Budget failure must propagate.
  after('readBlock(){try{this.#fe()}catch(e){', 'if(e instanceof DecodedStreamLimitError)throw e;');
  after('class XRef{', 'decodedStreamBudget=new DecodedStreamBudget;');

  // Retain the original arguments, including PDF.js pageProxyId. Re-entry
  // during a synchronous turn shares the outer task's budget.
  const page = source.slice(source.indexOf('class Page{'), source.indexOf('class PDFDocument{'));
  for (const name of ['getContentStream', 'save', 'getOperatorList', 'extractTextContent',
    'getStructTree', 'getAnnotationsData', 'collectAnnotationsByType']) {
    const signature = 'async ' + name + '(';
    const offset = page.indexOf(signature);
    if (offset < 0 || offset !== page.lastIndexOf(signature)) throw Error('Missing Page method ' + name);
    const header = page.slice(offset, page.indexOf('){', offset) + 2);
    const guard = 'if(!decodedStreamTurn)return withDecodedStreamBudget(()=>this.' + name + '(...arguments));';
    source = once(source, header + page.slice(offset + header.length, offset + header.length + 35),
      header + guard + page.slice(offset + header.length, offset + header.length + 35));
  }
  // An annotation task calls text extraction after awaiting the annotations.
  // Enqueuing this nested call would deadlock the task on its own budget.
  const nested = 'this.extractTextContent({handler:e,task:t,includeMarkedContent:!1,disableNormalization:!1,sink:null,intersector:a})';
  patch(nested, '(()=>{decodedStreamTurn++;try{return ' + nested + '}finally{decodedStreamTurn--}})()');
  return source;
}

try {
  writeFileSync(join(temp, 'source.tgz'), archive);
  execFileSync('tar', ['xzf', 'source.tgz', 'package/LICENSE', 'package/build/pdf.min.mjs',
    'package/build/pdf.worker.min.mjs', 'package/cmaps', 'package/iccs', 'package/standard_fonts',
    'package/wasm', 'package/web/pdf_viewer.css', 'package/web/pdf_viewer.mjs', 'package/web/images'],
  { cwd: temp });
  // The viewer stylesheet names its assets. The core builds annotation
  // filenames from the PDF at runtime. Keep those even without a CSS URL.
  const css = read('web/pdf_viewer.css');
  const viewerSource = read('web/pdf_viewer.mjs');
  const coreSource = read('build/pdf.min.mjs');
  for (const file of readdirSync(join(dir, 'web/images'))) {
    if (!file.startsWith('annotation-') && !css.includes(file) &&
        !viewerSource.includes(file) && !coreSource.includes(file)) {
      rmSync(join(dir, 'web/images', file));
    }
  }
  for (const file of ['quickjs-eval.js', 'quickjs-eval.wasm']) rmSync(join(dir, 'wasm', file));
  let viewer = once(viewerSource, 'const DEFAULT_CACHE_SIZE = 10;', 'const DEFAULT_CACHE_SIZE = 3;');
  // The page keeps both managers after eviction. Clear their arrays on cancel,
  // including partial renders, but keep them when zoom only hides the layer.
  const cancel = '    this.highlighter?.disable();\n    this.accessibilityManager?.disable();';
  viewer = once(viewer, cancel, cancel +
    '\n    this.highlighter?.setTextMapping(null, null);\n    this.accessibilityManager?.setTextMapping(null);');
  write('web/pdf_viewer.mjs', once(viewer, '    const {\n      width,\n      height\n    } = viewport;\n    const area = this.#detailArea;',
    '    const width = this.pageView.div.clientWidth || viewport.width;\n    const height = this.pageView.div.clientHeight || viewport.height;\n    const area = this.#detailArea;'));
  const complete = 'A.renderTasks.delete(T);if(E){const{recordedBBoxes:t}=T;';
  write('build/pdf.min.mjs', once(coreSource, complete, complete.replace('if(E)', 'if(E&&!t)')));
  write('build/pdf.worker.min.mjs', worker(read('build/pdf.worker.min.mjs')));
  const note = ['Version: ' + version, 'Source: pdfjs-dist@' + version, 'Integrity: ' + integrity,
    'Update: node tools/update_pdfjs.mjs <verified npm tarball>',
    'Patches: three-page cache, release text mappings on cancellation, CSS-rounded detail dimensions, complete render bounds only, bounded software decoding (64 MiB per stream, 256 MiB cumulative allocations per page task), image filters last.',
    'Omitted: PDF scripting runtime and unused viewer images.', ''].join('\n');
  const dest = 'src/vendor/pdfjs';
  renameSync(dest, join(temp, 'previous'));
  keepBackup = true;
  try {
    renameSync(dir, dest);
  } catch (error) {
    renameSync(join(temp, 'previous'), dest);
    keepBackup = false;
    throw error;
  }
  writeFileSync('src/vendor/PDFJS_VERSION', note);
  keepBackup = false;
} finally {
  if (!keepBackup) rmSync(temp, { recursive: true, force: true });
  else console.error('Previous PDF.js files retained in', temp);
}
