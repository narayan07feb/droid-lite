// Branch changes: `-z` name-status parsing (renames and copies keep the old name for the diff's left side).
const assert = require('assert');
const { parseNameStatus: p } = require('../branchChanges.js');
assert.deepStrictEqual(p('M\0src/a.kt\0A\0b.kt\0R087\0old/c.kt\0new/c.kt\0D\0d.kt\0C100\0e.kt\0f.kt\0'), [
  { code: 'M', path: 'src/a.kt', old: 'src/a.kt' }, { code: 'A', path: 'b.kt', old: 'b.kt' },
  { code: 'R', path: 'new/c.kt', old: 'old/c.kt' }, { code: 'D', path: 'd.kt', old: 'd.kt' },
  { code: 'C', path: 'f.kt', old: 'e.kt' }]);
// names git would quote without -z: non-ASCII, a tab, a quote
assert.deepStrictEqual(p('M\0café.kt\0A\0a\tb "c".kt\0').map(f => f.path), ['café.kt', 'a\tb "c".kt']);
assert.deepStrictEqual(p(''), []);
assert.deepStrictEqual(p(null), []);
console.log('branch changes: ok');
