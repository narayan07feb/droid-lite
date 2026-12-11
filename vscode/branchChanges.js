// Branch changes: the files this branch changed since it left its base (what its pull request
// shows), each opening a diff of the committed versions, like the app's Changes view (src/git.rs).
const cp = require('child_process');
const path = require('path');

// git reads these from the environment before its working folder: a value inherited from a terminal
// would point every call at another repository
const REPO_VARS = /^GIT_(DIR|WORK_TREE|INDEX_FILE|COMMON_DIR|OBJECT_DIRECTORY|ALTERNATE_OBJECT_DIRECTORIES|NAMESPACE|PREFIX)$/;
const env = () => Object.fromEntries(Object.entries(process.env).filter(([k]) => !REPO_VARS.test(k)));
const exec = (cmd, args, cwd, encoding = 'utf8') => new Promise(res =>
  cp.execFile(cmd, args, { cwd, env: env(), encoding, maxBuffer: 64 << 20, timeout: 15000 },
    (e, out, err) => res({ e, out, err: String(err || '') })));
const run = async (cmd, args, cwd) => { const r = await exec(cmd, args, cwd); return r.e ? null : String(r.out); };
// one line of git output: only the newline goes (a path may end in a space)
const line = s => (s === null ? '' : s.replace(/\n$/, ''));
const ZERO = /^0+$/;

/** `git diff --raw -z` output (bytes) -> [{code, path, old, oldMode, newMode, oldSha, newSha, bad}]. */
function parseRaw(buf) {
  const t = [];
  for (let i = 0, j; i < buf.length; i = j + 1) {
    j = buf.indexOf(0, i);
    if (j < 0) j = buf.length;
    t.push(buf.subarray(i, j));
  }
  const files = [];
  const name = b => { const s = b.toString('utf8'); return { s, bad: !Buffer.from(s, 'utf8').equals(b) }; };
  for (let i = 0; i + 1 < t.length;) {
    const [oldMode, newMode, oldSha, newSha, status] = t[i].toString('utf8').replace(/^:/, '').split(' ');
    const code = status[0];
    const two = code === 'R' || code === 'C';
    const old = name(t[i + 1]);
    const now = two ? name(t[i + 2]) : old;
    files.push({ code, path: now.s, old: old.s, oldMode, newMode, oldSha, newSha, bad: old.bad || now.bad });
    i += two ? 3 : 2;
  }
  return files;
}

/** The fetch remote whose URL is `host/owner/repo` (`git remote -v` output), or null. */
function pickRemote(remotes, host, repo) {
  const want = `${host}/${repo}`.toLowerCase();
  for (const l of String(remotes || '').split('\n')) {
    const [name, url, kind] = l.split(/\s+/);
    if (kind !== '(fetch)') continue;
    // https://host/owner/repo(.git), ssh://git@host/owner/repo, git@host:owner/repo
    const m = url.toLowerCase().replace(/\.git$/, '').replace(/\/$/, '').match(/^(?:[a-z+]+:\/\/)?(?:[^@/]+@)?([^/:]+)(?::\d+)?[/:]([^/]+\/[^/]+)$/);
    if (m && `${m[1]}/${m[2]}` === want) return name;
  }
  return null;
}

/** Blob bytes as text: UTF-16 with a byte order mark, else UTF-8 (a UTF-8 mark is dropped). */
function decode(buf) {
  if (buf[0] === 0xff && buf[1] === 0xfe) return buf.subarray(2).toString('utf16le');
  if (buf[0] === 0xfe && buf[1] === 0xff) {
    const b = Buffer.from(buf.subarray(2, 2 + ((buf.length - 2) & ~1)));
    return b.swap16().toString('utf16le');
  }
  return buf.toString('utf8').replace(/^﻿/, '');
}

/** A full ref: its commit id, null when the ref does not exist, or undefined when git failed. */
async function commitOf(ref, top) {
  const r = await exec('git', ['rev-parse', '--verify', '-q', `${ref}^{commit}`], top);
  if (!r.e) return line(String(r.out));
  return r.e.code === 1 && !r.e.killed && !r.err.trim() ? null : undefined;
}

const RETRY = 'Could not read the base (git or gh failed or timed out): press Refresh to retry';

/** The base {base, tip}: the pull request's base branch on the remote of its repository, else origin/main or origin/master. */
async function findBase(top) {
  const pr = await exec('gh', ['pr', 'view', '--json', 'baseRefName,url', '-q', '.baseRefName + " " + .url'], top);
  if (!pr.e) {
    const [ref, url] = String(pr.out).trim().split(' ');
    const m = (url || '').match(/^https?:\/\/([^/]+)\/([^/]+\/[^/]+)\/pull\//);
    const remote = m && pickRemote(await run('git', ['remote', '-v'], top), m[1], m[2]);
    if (!remote) return { note: `No git remote fetches ${m ? m[1] + '/' + m[2] : url} (the pull request's repository): add it, then press Refresh` };
    const tip = await commitOf(`refs/remotes/${remote}/${ref}`, top);
    if (tip === undefined) return { note: RETRY };
    return tip ? { base: `${remote}/${ref}`, tip } : { note: `Fetch ${remote}/${ref} (the pull request's base), then press Refresh` };
  }
  // no gh, not signed in, no remote or no pull request: the usual default branch; any other failure (a timeout) says so
  if (!(pr.e.code === 'ENOENT' || /no pull requests found|no git remotes|auth login|not logged in/i.test(pr.err))) return { note: RETRY };
  for (const [base, ref] of [['origin/main', 'refs/remotes/origin/main'], ['origin/master', 'refs/remotes/origin/master'],
    ['main', 'refs/heads/main'], ['master', 'refs/heads/master']]) {
    const tip = await commitOf(ref, top);
    if (tip === undefined) return { note: RETRY };
    if (tip) return { base, tip };
  }
  return { note: 'No base branch (origin/main or origin/master): fetch one, then press Refresh' };
}

function register(ctx) {
  const vscode = require('vscode');
  const SCHEME = 'droidlite-base';
  // Sides by id: the URI carries only an id this activation issued (a random token, one id per
  // file and object), so a crafted URI or a tab restored after a reload reads no other file.
  const token = require('crypto').randomBytes(8).toString('hex');
  const sides = new Map(); // id -> side
  const ids = new Map(); // top, object, path -> id
  ctx.subscriptions.push(vscode.workspace.registerTextDocumentContentProvider(SCHEME, {
    provideTextDocumentContent: async uri => {
      const s = sides.get(uri.query);
      if (!s || uri.path !== '/' + s.path) return '(Open this diff again from the Branch changes view.)';
      if (ZERO.test(s.sha)) return ''; // the file did not exist on this side
      if (s.mode === '160000') return `Subproject commit ${s.sha}\n`; // a submodule, shown as git shows it
      const r = await exec('git', ['cat-file', 'blob', s.sha], s.top, 'buffer');
      if (r.e) return '(git cat-file failed or timed out: reopen the diff to retry.)';
      try { return decode(r.out); } catch { return '(This file cannot be shown as text.)'; }
    },
  }));
  const side = (top, sha, mode, rel) => {
    const key = [top, sha, mode, rel].join('\0');
    if (!ids.has(key)) {
      ids.set(key, `${token}-${ids.size}`);
      sides.set(ids.get(key), { top, sha, mode, path: rel });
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
      const g = generation;
      const describe = text => { if (view && g === generation) view.description = text; };
      describe('');
      // shortcut: only the first workspace folder's repository; add one root per folder if multi-root is needed
      const root = vscode.workspace.workspaceFolders?.[0]?.uri.fsPath;
      if (!root) return [note('Open a project folder')];
      const top = line(await run('git', ['rev-parse', '--show-toplevel'], root));
      if (!top) return [note('Not a git repository')];
      let f = found;
      if (!f || f.top !== top) {
        f = { top, ...(await findBase(top)) };
        if (g === generation) found = f;
      }
      if (!f.base) return [note(f.note)];
      // one set of commits for the list and both sides, even if a branch moves meanwhile
      const head = await commitOf('HEAD', top);
      const sha = head && line(await run('git', ['merge-base', f.tip, head], top));
      if (!sha) return [note(head === undefined ? RETRY : `No common ancestor with ${f.base}`)];
      const r = await exec('git', ['diff', '--no-ext-diff', '--raw', '-z', '-M', '--no-abbrev', sha, head], top, 'buffer');
      if (r.e) return [note('git diff failed or timed out: press Refresh to retry')];
      const files = parseRaw(r.out);
      describe(`${files.length} files vs ${f.base}`);
      if (!files.length) return [note(`No changes since ${f.base}`)];
      return files.map(x => {
        if (x.bad) return note(`${x.code}  (a file name that is not UTF-8: open it with git)`);
        const item = new vscode.TreeItem(path.basename(x.path));
        item.resourceUri = vscode.Uri.file(path.join(top, x.path));
        item.description = `${x.code}  ${path.dirname(x.path) === '.' ? '' : path.dirname(x.path)}`;
        item.tooltip = `${x.code} ${x.old !== x.path ? x.old + ' -> ' : ''}${x.path}`;
        // both sides are the committed versions: what the pull request shows
        const left = side(top, x.oldSha, x.oldMode, x.old);
        const right = side(top, x.newSha, x.newMode, x.path);
        item.command = { command: 'vscode.diff', title: 'Open diff', arguments: [left, right, `${path.basename(x.path)} (${f.base}...HEAD)`] };
        return item;
      });
    },
  };
  view = vscode.window.createTreeView('droidLite.branchChanges', { treeDataProvider: provider });
  ctx.subscriptions.push(view,
    vscode.commands.registerCommand('droidLite.refreshBranchChanges', () => { generation++; found = null; changed.fire(); }),
    vscode.window.onDidChangeWindowState(s => s.focused && changed.fire()));
}

module.exports = { register, parseRaw, pickRemote, decode, env };
