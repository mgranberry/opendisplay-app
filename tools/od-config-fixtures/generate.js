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
