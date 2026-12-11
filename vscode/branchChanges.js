// Branch changes: the files this branch changed since it left its base (what its pull request
// shows), each opening a diff against the base, like the app's Changes view (src/git.rs).
const cp = require('child_process');
const path = require('path');

const run = (cmd, args, cwd) => new Promise(res =>
  cp.execFile(cmd, args, { cwd, maxBuffer: 64 << 20 }, (e, out) => res(e ? null : String(out))));

/** `git diff --name-status -M` lines -> [{code, path, old}] (a rename keeps its old name). */
function parseNameStatus(out) {
  return String(out || '').split('\n').filter(Boolean).map(l => {
    const f = l.split('\t');
    return { code: f[0][0], path: f[f.length - 1], old: f.length > 2 ? f[1] : f[f.length - 1] };
  });
}

/** The base: the pull request's base branch when `gh` knows one, else origin/main or origin/master. */
async function findBase(top) {
  const pr = (await run('gh', ['pr', 'view', '--json', 'baseRefName', '-q', '.baseRefName'], top) || '').trim();
  for (const b of [pr && `origin/${pr}`, 'origin/main', 'origin/master', 'main', 'master'].filter(Boolean)) {
    if (await run('git', ['rev-parse', '--verify', '-q', b], top) !== null) return b;
  }
  return null;
}

function register(ctx) {
  const vscode = require('vscode');
  const SCHEME = 'droidlite-base';
  // left side of a diff: the file as it was where the branch left its base ('' = did not exist)
  ctx.subscriptions.push(vscode.workspace.registerTextDocumentContentProvider(SCHEME, {
    provideTextDocumentContent: async uri => {
      const q = JSON.parse(uri.query);
      return q.sha ? (await run('git', ['show', `${q.sha}:${q.path}`], q.top)) || '' : '';
    },
  }));
  const side = (top, sha, rel) => vscode.Uri.from({ scheme: SCHEME, path: '/' + rel, query: JSON.stringify({ top, sha, path: rel }) });
  const note = text => new vscode.TreeItem(text);

  const changed = new vscode.EventEmitter();
  let view;
  const provider = {
    onDidChangeTreeData: changed.event,
    getTreeItem: x => x,
    async getChildren() {
      const root = vscode.workspace.workspaceFolders?.[0]?.uri.fsPath;
      if (!root) return [note('Open a project folder')];
      const top = (await run('git', ['rev-parse', '--show-toplevel'], root) || '').trim();
      if (!top) return [note('Not a git repository')];
      const base = await findBase(top);
      if (!base) return [note('No base branch found (origin/main or origin/master)')];
      const sha = (await run('git', ['merge-base', base, 'HEAD'], top) || '').trim();
      const files = parseNameStatus(await run('git', ['diff', '--no-ext-diff', '--name-status', '-M', `${base}...HEAD`], top));
      if (view) view.description = `${files.length} files vs ${base}`;
      if (!files.length) return [note(`No changes since ${base}`)];
      return files.map(f => {
        const uri = vscode.Uri.file(path.join(top, f.path));
        const item = new vscode.TreeItem(path.basename(f.path));
        item.resourceUri = uri;
        item.description = `${f.code}  ${path.dirname(f.path) === '.' ? '' : path.dirname(f.path)}`;
        item.tooltip = `${f.code} ${f.old !== f.path ? f.old + ' -> ' : ''}${f.path}`;
        const left = side(top, f.code === 'A' ? '' : sha, f.old);
        const right = f.code === 'D' ? side(top, '', f.path) : uri;
        item.command = { command: 'vscode.diff', title: 'Open diff', arguments: [left, right, `${path.basename(f.path)} (${base}...HEAD)`] };
        return item;
      });
    },
  };
  view = vscode.window.createTreeView('droidLite.branchChanges', { treeDataProvider: provider });
  const refresh = () => changed.fire();
  ctx.subscriptions.push(view,
    vscode.commands.registerCommand('droidLite.refreshBranchChanges', refresh),
    vscode.window.onDidChangeWindowState(s => s.focused && refresh()));
}

module.exports = { register, parseNameStatus };
