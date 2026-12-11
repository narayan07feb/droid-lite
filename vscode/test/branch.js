// Branch changes: name-status parsing (renames keep the old name for the diff's left side).
const assert = require('assert');
const { parseNameStatus: p } = require('../branchChanges.js');
assert.deepStrictEqual(p('M\tsrc/a.kt\nA\tb.kt\nR087\told/c.kt\tnew/c.kt\nD\td.kt\n'), [
  { code: 'M', path: 'src/a.kt', old: 'src/a.kt' }, { code: 'A', path: 'b.kt', old: 'b.kt' },
  { code: 'R', path: 'new/c.kt', old: 'old/c.kt' }, { code: 'D', path: 'd.kt', old: 'd.kt' }]);
assert.deepStrictEqual(p(''), []);
console.log('branch changes: ok');
