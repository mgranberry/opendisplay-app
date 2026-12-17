// Differential oracle: runs the OpenDisplay web toolbox's own config serializer
// (`collectPacketBytes` and its helpers, lifted verbatim from index.html) over JSON documents.
//
// usage: node web_toolbox_oracle.js <toolbox dir>   (NDJSON documents on stdin, hex bytes on stdout)
const fs = require('fs');
const cp = require('child_process');

const dir = process.argv[2];
const html = fs.readFileSync(dir + '/index.html', 'utf8');

function extract(name) {
  const start = html.indexOf('function ' + name + '(');
  if (start < 0) throw new Error('missing ' + name);
  let depth = 0;
  for (let i = html.indexOf('{', start); i < html.length; i++) {
    if (html[i] === '{') depth++;
    else if (html[i] === '}' && --depth === 0) return html.slice(start, i + 1);
  }
  throw new Error('unbalanced ' + name);
}

const yamlToJson = cp.execFileSync('python3', ['-c',
  'import sys,json,yaml;print(json.dumps(yaml.safe_load(open(sys.argv[1]))["ble_proto"]))',
  dir + '/config.yaml'], { maxBuffer: 1 << 26 }).toString();
const schema = JSON.parse(yamlToJson);

const bleLib = null;
const document = { getElementById: () => ({ _getVersion: null }) };
const tbFlash = (m) => { throw new Error(m); };
const sources = ['parseSizeToken', 'crc16ccitt', 'numToBytesLE', 'parseValueToNumber',
  'parseValueToBytes', 'comparePacketInstancesById', 'collectPacketBytes'].map(extract).join('\n');
const lines = fs.readFileSync(0, 'utf8').split('\n').filter(Boolean);
for (const line of lines) {
  const doc = JSON.parse(line);
  const packets = doc.packets.map((p) => {
    const inst = { pid: String(p.id) };
    if (p.raw != null) {
      if (parseInt(p.id, 10) >= 128) inst.raw = p.raw; else inst.rawLegacy = p.raw;
    } else inst.fields = p.fields;
    return inst;
  });
  const out = new Function('schema', 'bleLib', 'document', 'tbFlash', 'instances',
    sources + '\nreturn collectPacketBytes();')(schema, bleLib, document, tbFlash, { packets });
  console.log(Buffer.from(out).toString('hex'));
}
