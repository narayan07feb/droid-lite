// Branch changes: the files this branch changed since it left its base (what its pull request
// shows), each opening a diff against the base, like the app's Changes view (src/git.rs).
const cp = require('child_process');
const fs = require('fs');
const path = require('path');

const exec = (cmd, args, cwd, encoding = 'utf8') => new Promise(res =>
  cp.execFile(cmd, args, { cwd, encoding, maxBuffer: 64 << 20, timeout: 15000 }, (e, out, err) => res({ e, out, err: String(err || '') })));
const run = async (cmd, args, cwd) => { const r = await exec(cmd, args, cwd); return r.e ? null : String(r.out); };
// one line of git output: only the newline goes (a path may end in a space)
const line = s => (s === null ? '' : s.replace(/\n$/, ''));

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

/** The remote whose URL is the GitHub repository `owner/repo` (`git remote -v` output), or null. */
function pickRemote(remotes, repo) {
  const want = repo.toLowerCase();
  for (const l of String(remotes || '').split('\n')) {
    const [name, url] = l.split(/\s+/);
    if (url && url.toLowerCase().replace(/\.git$/, '').replace(/\/$/, '').match(/[/:]([^/:]+\/[^/:]+)$/)?.[1] === want) return name;
  }
  return null;
}

/** Blob bytes as text: UTF-16 with a byte order mark, else UTF-8 (a UTF-8 mark is dropped). */
function decode(buf) {
  if (buf[0] === 0xff && buf[1] === 0xfe) return buf.subarray(2).toString('utf16le');
  if (buf[0] === 0xfe && buf[1] === 0xff) return Buffer.from(buf.subarray(2)).swap16().toString('utf16le');
  return buf.toString('utf8').replace(/^﻿/, '');
}

/** The base: the pull request's base branch on the remote of its repository, else origin/main or origin/master. */
async function findBase(top) {
  const ok = async b => await run('git', ['rev-parse', '--verify', '-q', `${b}^{commit}`], top) !== null;
  const pr = await exec('gh', ['pr', 'view', '--json', 'baseRefName,url', '-q', '.baseRefName + " " + .url'], top);
  if (!pr.e) {
    const [ref, url] = String(pr.out).trim().split(' ');
    const repo = (url || '').match(/github[^/]*\/([^/]+\/[^/]+)\/pull\//)?.[1];
    const remote = repo && pickRemote(await run('git', ['remote', '-v'], top), repo);
    if (!remote) return { note: `No git remote for ${repo || url} (the pull request's repository): add and fetch it, then press Refresh` };
    return (await ok(`${remote}/${ref}`)) ? { base: `${remote}/${ref}` } : { note: `Fetch ${remote}/${ref} (the pull request's base), then press Refresh` };
  }
  // no gh, not signed in, no remote or no pull request: the usual default branch; any other failure (a timeout) says so
  if (!(pr.e.code === 'ENOENT' || /no pull requests found|no git remotes|auth login|not logged in/i.test(pr.err))) {
    return { note: 'Could not read the pull request (gh failed or timed out): press Refresh to retry' };
  }
  for (const b of ['origin/main', 'origin/master', 'main', 'master']) if (await ok(b)) return { base: b };
  return { note: 'No base branch (origin/main or origin/master): fetch one, then press Refresh' };
}

function register(ctx) {
  const vscode = require('vscode');
  const SCHEME = 'droidlite-base';
  // Sides by id: the URI carries only an id this activation issued (a random token, one id per
  // file and commit), so a crafted URI or a tab restored after a reload reads no other file.
  const token = require('crypto').randomBytes(8).toString('hex');
  const sides = new Map(); // id -> side
  const ids = new Map(); // top, sha, path -> id
  ctx.subscriptions.push(vscode.workspace.registerTextDocumentContentProvider(SCHEME, {
    provideTextDocumentContent: async uri => {
      const s = sides.get(uri.query);
      if (!s || uri.path !== '/' + s.path) return '(Open this diff again from the Branch changes view.)';
      if (!s.sha) return '';
      const r = await exec('git', ['show', `${s.sha}:${s.path}`], s.top, 'buffer');
      return r.e ? '(git show failed or timed out: reopen the diff to retry.)' : decode(r.out);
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
  let generation = 0; // Refresh bumps it, so a lookup that started before cannot bring back its answer
  const provider = {
    onDidChangeTreeData: changed.event,
    getTreeItem: x => x,
    async getChildren() {
      if (view) view.description = '';
      // shortcut: only the first workspace folder's repository; add one root per folder if multi-root is needed
      const root = vscode.workspace.workspaceFolders?.[0]?.uri.fsPath;
      if (!root) return [note('Open a project folder')];
      const top = line(await run('git', ['rev-parse', '--show-toplevel'], root));
      if (!top) return [note('Not a git repository')];
      let f = found;
      if (!f || f.top !== top) {
        const g = generation;
        f = { top, ...(await findBase(top)) };
        if (g === generation) found = f;
      }
      const { base } = f;
      if (!base) return [note(f.note)];
      // one set of commits for the list and both sides, even if a branch moves meanwhile
      const head = line(await run('git', ['rev-parse', 'HEAD'], top));
      const tip = line(await run('git', ['rev-parse', `${base}^{commit}`], top));
      const sha = head && tip && line(await run('git', ['merge-base', tip, head], top));
      if (!sha) return [note(`No common ancestor with ${base}`)];
      const out = await run('git', ['diff', '--no-ext-diff', '--name-status', '-z', '-M', sha, head], top);
      if (out === null) return [note('git diff failed or timed out: press Refresh to retry')];
      const files = parseNameStatus(out);
      if (view) view.description = `${files.length} files vs ${base}`;
      if (!files.length) return [note(`No changes since ${base}`)];
      return files.map(f => {
        const abs = path.join(top, f.path);
        const uri = vscode.Uri.file(abs);
        const item = new vscode.TreeItem(path.basename(f.path));
        item.resourceUri = uri;
        item.description = `${f.code}  ${path.dirname(f.path) === '.' ? '' : path.dirname(f.path)}`;
        item.tooltip = `${f.code} ${f.old !== f.path ? f.old + ' -> ' : ''}${f.path}`;
        const left = side(top, f.code === 'A' ? '' : sha, f.old);
        // the right side is the file on disk, so uncommitted edits show too; a symlink (its target
        // file would open) or a file gone from disk shows the branch's committed version
        let disk = null;
        try { disk = fs.lstatSync(abs); } catch { /* not on disk */ }
        const right = f.code === 'D' ? side(top, '', f.path) : !disk || disk.isSymbolicLink() ? side(top, head, f.path) : uri;
        item.command = { command: 'vscode.diff', title: 'Open diff', arguments: [left, right, `${path.basename(f.path)} (${base}...HEAD)`] };
        return item;
      });
    },
  };
  view = vscode.window.createTreeView('droidLite.branchChanges', { treeDataProvider: provider });
  ctx.subscriptions.push(view,
    vscode.commands.registerCommand('droidLite.refreshBranchChanges', () => { generation++; found = null; changed.fire(); }),
    vscode.window.onDidChangeWindowState(s => s.focused && changed.fire()));
}

module.exports = { register, parseNameStatus, pickRemote, decode };
