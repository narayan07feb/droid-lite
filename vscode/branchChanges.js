// Branch changes: the files this branch changed since it left its base (what its pull request
// shows), each opening a diff against the base, like the app's Changes view (src/git.rs).
const cp = require('child_process');
const path = require('path');

const run = (cmd, args, cwd) => new Promise(res =>
  cp.execFile(cmd, args, { cwd, maxBuffer: 64 << 20, timeout: 15000 }, (e, out) => res(e ? null : String(out))));

/** `git diff --name-status -z -M` output -> [{code, path, old}] (a rename or copy keeps its old name). */
function parseNameStatus(out) {
  const t = String(out || '').split('\0');
  const files = [];
  for (let i = 0; i + 1 < t.length && t[i];) {
    const code = t[i][0];
    const two = code === 'R' || code === 'C';
    files.push({ code, path: t[i + (two ? 2 : 1)], old: t[i + 1] });
    i += two ? 3 : 2;
  }
  return files;
}

/** The base: the pull request's base branch when `gh` knows one, else origin/main or origin/master. */
async function findBase(top) {
  const ok = async b => await run('git', ['rev-parse', '--verify', '-q', b], top) !== null;
  const pr = (await run('gh', ['pr', 'view', '--json', 'baseRefName', '-q', '.baseRefName'], top) || '').trim();
  if (pr) return (await ok(`origin/${pr}`)) ? { base: `origin/${pr}` } : { note: `Fetch origin/${pr}, the pull request's base` };
  for (const b of ['origin/main', 'origin/master', 'main', 'master']) if (await ok(b)) return { base: b };
  return { note: 'No base branch found (origin/main or origin/master)' };
}

function register(ctx) {
  const vscode = require('vscode');
  const SCHEME = 'droidlite-base';
  // Left sides by id: the URI carries only an id this activation issued (a random token, one id
  // per file and base), so a crafted URI or a tab restored after a reload reads no other file.
  const token = require('crypto').randomBytes(8).toString('hex');
  const sides = new Map(); // id -> side
  const ids = new Map(); // top, sha, path -> id
  ctx.subscriptions.push(vscode.workspace.registerTextDocumentContentProvider(SCHEME, {
    provideTextDocumentContent: async uri => {
      const s = sides.get(uri.query);
      if (!s || uri.path !== '/' + s.path) return '(Open this diff again from the Branch changes view.)';
      if (!s.sha) return '';
      const text = await run('git', ['show', `${s.sha}:${s.path}`], s.top);
      return text ?? '(git show failed or timed out: reopen the diff to retry.)';
    },
  }));
  const side = (top, sha, rel) => {
    const key = [top, sha, rel].join('\0');
    if (!ids.has(key)) {
      ids.set(key, `${token}-${ids.size}`);
      sides.set(ids.get(key), { top, sha, path: rel });
    }
    return vscode.Uri.from({ scheme: SCHEME, path: '/' + rel, query: ids.get(key) });
  };
  const note = text => new vscode.TreeItem(text);

  const changed = new vscode.EventEmitter();
  let view;
  let found = null; // the base, found again only by the Refresh button (gh is a network call)
  const provider = {
    onDidChangeTreeData: changed.event,
    getTreeItem: x => x,
    async getChildren() {
      if (view) view.description = '';
      // shortcut: only the first workspace folder's repository; add one root per folder if multi-root is needed
      const root = vscode.workspace.workspaceFolders?.[0]?.uri.fsPath;
      if (!root) return [note('Open a project folder')];
      const top = (await run('git', ['rev-parse', '--show-toplevel'], root) || '').trim();
      if (!top) return [note('Not a git repository')];
      if (!found || found.top !== top) found = { top, ...(await findBase(top)) };
      const { base } = found;
      if (!base) { const n = found.note; found = null; return [note(n)]; } // only a found base is kept
      const sha = (await run('git', ['merge-base', base, 'HEAD'], top) || '').trim();
      if (!sha) return [note(`No common ancestor with ${base}`)];
      const out = await run('git', ['diff', '--no-ext-diff', '--name-status', '-z', '-M', `${base}...HEAD`], top);
      if (out === null) return [note('git diff failed or timed out: press Refresh to retry')];
      const files = parseNameStatus(out);
      if (view) view.description = `${files.length} files vs ${base}`;
      if (!files.length) return [note(`No changes since ${base}`)];
      return files.map(f => {
        const uri = vscode.Uri.file(path.join(top, f.path));
        const item = new vscode.TreeItem(path.basename(f.path));
        item.resourceUri = uri;
        item.description = `${f.code}  ${path.dirname(f.path) === '.' ? '' : path.dirname(f.path)}`;
        item.tooltip = `${f.code} ${f.old !== f.path ? f.old + ' -> ' : ''}${f.path}`;
        const left = side(top, f.code === 'A' ? '' : sha, f.old);
        // the right side is the file on disk, so uncommitted edits to a listed file show too
        const right = f.code === 'D' ? side(top, '', f.path) : uri;
        item.command = { command: 'vscode.diff', title: 'Open diff', arguments: [left, right, `${path.basename(f.path)} (${base}...HEAD)`] };
        return item;
      });
    },
  };
  view = vscode.window.createTreeView('droidLite.branchChanges', { treeDataProvider: provider });
  ctx.subscriptions.push(view,
    vscode.commands.registerCommand('droidLite.refreshBranchChanges', () => { found = null; changed.fire(); }),
    vscode.window.onDidChangeWindowState(s => s.focused && changed.fire()));
}

module.exports = { register, parseNameStatus };
