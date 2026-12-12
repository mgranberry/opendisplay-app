'use strict';

// Regenerate the checked-in OpenDisplay Toolbox configuration fixtures from the
// pinned opendisplay.org submodule. Run from any working directory:
//   node tools/od-config-fixtures/generate.js
const fs = require('node:fs');
const path = require('node:path');

const root = path.resolve(__dirname, '../..');
const website = path.join(root, 'upstream/opendisplay.org');
const toolbox = path.join(website, 'httpdocs/firmware/toolbox');
const presetsDoc = JSON.parse(fs.readFileSync(path.join(toolbox, 'simple_config_presets.json'), 'utf8'));
const schema = require(path.join(website, 'tests/helpers/toolbox-compose.js')).schemaOf();
const simplePresets = require(path.join(website, 'httpdocs/js/od-simple-presets.js'));
const v3 = require(path.join(website, 'httpdocs/js/od-v3.js'));
const compose = require(path.join(website, 'tests/helpers/toolbox-compose.js'));
const presets = simplePresets.toToolboxPresets(presetsDoc, schema);
const driveDb = v3.buildDriveDb({ presets });

const cases = [
  { board: 'inkplate-5v2', display: 'inkplate-5v2-1280x720', file: 'inkplate-5v2.bin' },
  { board: 'en04', display: 'ep154-200x200', file: 'en04-ep154-200x200.bin' },
];
const output = path.join(root, 'crates/od-proto/tests/fixtures/toolbox');
fs.mkdirSync(output, { recursive: true });

function crc16Ccitt(bytes) {
  let crc = 0xffff;
  for (const byte of bytes) {
    crc ^= byte << 8;
    for (let bit = 0; bit < 8; bit++) {
      crc = crc & 0x8000 ? (crc << 1) ^ 0x1021 : crc << 1;
      crc &= 0xffff;
    }
  }
  return crc;
}

function wifiConfig(encoder, fields) {
  const system = Buffer.from(encoder.encode('1', {
    ic_type: '0', communication_modes: '0x04', device_flags: '0', pwr_pin: '0xff'
  }));
  const wifi = Buffer.from(encoder.encode('38', fields));
  const packetBytes = Buffer.from([
    0, 0x01, ...system,
    1, 0x26, ...wifi
  ]);
  const outer = Buffer.from([0, 0, schema.version, ...packetBytes]);
  const crc = crc16Ccitt(outer);
  const result = Buffer.alloc(outer.length + 2);
  outer.copy(result);
  result.writeUInt16LE(result.length, 0);
  result.writeUInt16LE(crc, result.length - 2);
  return result;
}

for (const item of cases) {
  const board = presets.driverBoards.find(candidate => candidate.id === item.board);
  const display = presets.displays.find(candidate => candidate.id === item.display);
  if (!board || !display || !simplePresets.offeredOn(presets, board, display, 'v3').offered) {
    throw new Error(`missing or unoffered fixture selection: ${item.board}/${item.display}`);
  }
  const toolboxModel = compose.makeToolbox({ presets, gen: 'v3', cls: board.driveClass, driveDb });
  const result = toolboxModel.compose(board, display, presets.powerOptions[0]);
  fs.writeFileSync(path.join(output, item.file), Buffer.from(result.bytes));
  console.log(`${item.board}/${item.display}: ${result.bytes.length} bytes -> ${item.file}`);
}

// Preserve every hardware-only board/display output plus Wi-Fi field variants
// as one compact corpus for the Rust envelope and config-read integration test.
const corpus = [];
const manifest = [];
let offset = 0;
for (const board of presets.driverBoards) {
  const toolboxModel = compose.makeToolbox({ presets, gen: 'v3', cls: board.driveClass, driveDb });
  for (const display of simplePresets.boardDisplays(presets, board)) {
    const bytes = Buffer.from(toolboxModel.compose(board, display, presets.powerOptions[0]).bytes);
    corpus.push(bytes);
    manifest.push(`hardware\t-\t${board.id}\t${display.id}\t${offset}\t${bytes.length}`);
    offset += bytes.length;
  }
}

// Wi-Fi is optional in the preset composer, so use the pinned page's field
// encoder for explicit credential boundary cases and build their small outer
// envelope with the same v1 packet framing and CRC rules.
const wifiBoard = presets.driverBoards.find(board => board.target === 'esp32');
const wifiDisplay = wifiBoard && simplePresets.boardDisplays(presets, wifiBoard)[0];
if (!wifiBoard || !wifiDisplay) throw new Error('pinned presets have no Wi-Fi-capable selection');
const wifiEncoder = compose.makeToolbox({ presets, gen: 'v3', cls: wifiBoard.driveClass, driveDb });
const wifiCases = [
  {
    name: 'wpa2-typical',
    fields: { ssid: 'Rodie fixture', password: 'correct horse battery', encryption_type: '3' }
  },
  {
    name: 'wpa3-max-credentials',
    fields: { ssid: 'S'.repeat(31), password: 'p'.repeat(31), encryption_type: '4' }
  },
  {
    name: 'open-network',
    fields: { ssid: 'Open fixture', password: '', encryption_type: '0' }
  }
];
for (const item of wifiCases) {
  const bytes = wifiConfig(wifiEncoder, item.fields);
  corpus.push(bytes);
  manifest.push(`wifi\t${item.name}\t${wifiBoard.id}\t${wifiDisplay.id}\t${offset}\t${bytes.length}`);
  offset += bytes.length;
}

fs.writeFileSync(path.join(output, 'toolbox-corpus.bin'), Buffer.concat(corpus));
fs.writeFileSync(path.join(output, 'toolbox-corpus.tsv'), `${manifest.join('\n')}\n`);
console.log(`${manifest.length} configs (${manifest.length - wifiCases.length} hardware, ${wifiCases.length} Wi-Fi): ${offset} bytes -> toolbox-corpus.bin`);
