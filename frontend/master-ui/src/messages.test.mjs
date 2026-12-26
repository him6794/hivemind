import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { zh } from './messages.mjs';

// The console is English in source and Chinese through the zh table. These tests keep every string that
// goes through a translation helper in that table, so a new label cannot ship in English alone.
const srcDir = path.dirname(fileURLToPath(import.meta.url));
const LOCALE_CODES = new Set(['en', 'zh']);
const CJK = /[\u3400-\u9fff\uff00-\uffef]/;

// Each pattern captures a string literal in the first capture group's quote and the text in the second.
const TRANSLATED_CALLS = [
  /\bt\(\s*(['"])((?:\\.|(?!\1)[^\\\n])*)\1/g,
  /\bmessage\(\s*(['"])((?:\\.|(?!\1)[^\\\n])*)\1/g,
  /\blocaleError\(\s*(['"])((?:\\.|(?!\1)[^\\\n])*)\1/g,
  /\bfailureStatus\(\s*(['"])((?:\\.|(?!\1)[^\\\n])*)\1/g,
  /\bsetStatus\(\s*(['"])((?:\\.|(?!\1)[^\\\n])*)\1/g,
  /\berrorMessage\([^;\n]*?,\s*(['"])((?:\\.|(?!\1)[^\\\n])*)\1\s*\)/g,
  /\btaskResponseError\([^;\n]*?,\s*(['"])((?:\\.|(?!\1)[^\\\n])*)\1/g,
  /\bsetSourceError\([^;\n]*?(['"])((?:\\.|(?!\1)[^\\\n])*)\1\s*\)/g,
  /\bmessage:\s*(['"])((?:\\.|(?!\1)[^\\\n])*)\1/g,
];

function unescapeLiteral(text) {
  return text.replace(/\\(n|['"\\])/g, (_, char) => (char === 'n' ? '\n' : char));
}

function placeholdersOf(text) {
  return [...new Set([...text.matchAll(/\{(\w+)\}/g)].map((match) => match[1]))].sort().join(',');
}

function sourceFiles(dir = srcDir, out = []) {
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) sourceFiles(full, out);
    else if (/\.(jsx|mjs)$/.test(entry.name) && !/\.test\.mjs$/.test(entry.name) && entry.name !== 'messages.mjs') {
      out.push(full);
    }
  }
  return out;
}

test('each zh key is written once, so no translation is silently replaced', () => {
  const source = fs.readFileSync(path.join(srcDir, 'messages.mjs'), 'utf8');
  const keys = [...source.matchAll(/^\s*(['"])((?:\\.|(?!\1)[^\\\n])*)\1\s*:/gm)].map((match) => unescapeLiteral(match[2]));
  assert.equal(keys.length, Object.keys(zh).length);
  assert.equal(new Set(keys).size, keys.length);
});

test('each translation keeps the placeholders of its English text and is written in Chinese', () => {
  for (const [key, value] of Object.entries(zh)) {
    assert.equal(placeholdersOf(value), placeholdersOf(key), `placeholders differ for ${JSON.stringify(key)}`);
    assert.match(value, CJK, `no Chinese text for ${JSON.stringify(key)}`);
  }
});

test('every string the console passes to a translation helper has a zh entry', () => {
  const missing = [];
  for (const file of sourceFiles()) {
    const text = fs.readFileSync(file, 'utf8');
    for (const pattern of TRANSLATED_CALLS) {
      for (const match of text.matchAll(pattern)) {
        const key = unescapeLiteral(match[2]);
        // An empty message means "no error" (for example `message: ''` for a valid task ID).
        if (key === '' || LOCALE_CODES.has(key) || Object.hasOwn(zh, key)) continue;
        missing.push(`${path.relative(srcDir, file)}: ${JSON.stringify(key)}`);
      }
    }
  }
  assert.deepEqual(missing, []);
});
