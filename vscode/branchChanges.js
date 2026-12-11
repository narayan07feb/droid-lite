// Branch changes: the files this branch changed since it left its base (what its pull request
// shows), each opening a diff of the committed versions, like the app's Changes view (src/git.rs).
const cp = require('child_process');
const path = require('path');

// git reads GIT_* variables before its working folder and config (GIT_DIR, GIT_CONFIG_COUNT with
// core.worktree, ...): one inherited from a terminal could point every call at another repository.
// Only the ones that sign in to a remote stay.
const KEEP = /^GIT_(SSH|SSH_COMMAND|SSH_VARIANT|ASKPASS|TERMINAL_PROMPT)$/;
const env = () => Object.fromEntries(Object.entries(process.env).filter(([k]) => !k.startsWith('GIT_') || KEEP.test(k)));
const MAX_BLOB = 16 << 20; // larger files are not shown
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

/** The fetch remotes whose URL is `host/owner/repo` (`git remote -v` output). */
function pickRemotes(remotes, host, repo) {
  const want = `${host}/${repo}`.toLowerCase();
  const names = [];
  for (const l of String(remotes || '').split('\n')) {
    const [name, url, kind] = l.split(/\s+/);
    if (kind !== '(fetch)') continue;
    // https://host/owner/repo(.git), ssh://git@host/owner/repo, git@host:owner/repo
    const m = url.toLowerCase().replace(/\/+$/, '').replace(/\.git$/, '').match(/^(?:[a-z+]+:\/\/)?(?:[^@/]+@)?([^/:]+)(?::\d+)?[/:]([^/]+\/[^/]+)$/);
    if (m && `${m[1]}/${m[2]}` === want) names.push(name);
  }
  return names;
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

const missing = r => r.e && r.e.code === 1 && !r.e.killed && !r.err.trim(); // a normal "no", not a failure

/** A full ref (or HEAD): its commit id, null when the ref does not exist, or undefined when git failed or it is no commit. */
async function commitOf(ref, top) {
  if (ref !== 'HEAD') {
    const has = await exec('git', ['show-ref', '--verify', '-q', ref], top);
    if (missing(has)) return null;
    if (has.e) return undefined;
  }
  const r = await exec('git', ['rev-parse', '--verify', '-q', `${ref}^{commit}`], top);
  return r.e ? undefined : line(String(r.out));
}

const RETRY = 'Could not read the base (git or gh failed or timed out): press Refresh to retry';

/** The base {base, ref} (ref: the full ref, read again on each load): the pull request's base branch on the remote of its repository, else origin/main or origin/master. */
async function findBase(top) {
  const pr = await exec('gh', ['pr', 'view', '--json', 'baseRefName,url', '-q', '.baseRefName + " " + .url'], top);
  if (!pr.e) {
    const [ref, url] = String(pr.out).trim().split(' ');
    const m = (url || '').match(/^https?:\/\/([^/:]+)(?::\d+)?\/([^/]+\/[^/]+)\/pull\//); // the host without a port, as for remotes
    const remotes = m ? pickRemotes(await run('git', ['remote', '-v'], top), m[1], m[2]) : [];
    for (const remote of remotes) {
      const tip = await commitOf(`refs/remotes/${remote}/${ref}`, top);
      if (tip === undefined) return { note: RETRY };
      if (tip) return { base: `${remote}/${ref}`, ref: `refs/remotes/${remote}/${ref}` };
    }
    // the PR's base is not here: the usual default branch, and the header says which ref to fetch
    const d = await defaultBase(top);
    const want = remotes.length ? `${remotes[0]}/${ref}` : `${ref} from ${m ? m[1] + '/' + m[2] : url}`;
    return d.base ? { ...d, hint: `fetch ${want} for the PR base` } : d;
  }
  // No PR (no gh, not a GitHub repository, no pull request): the usual default branch. Any other gh
  // failure (a timeout, no network, an expired token) also shows the default branch, and the header says so.
  const quiet = pr.e.code === 'ENOENT' || /no pull requests found|no git remotes|known GitHub host|auth login|could not determine current branch/i.test(pr.err);
  const d = await defaultBase(top);
  if (quiet || !d.base) return d;
  return { ...d, hint: `gh failed: ${pr.e.killed ? 'timed out' : pr.err.split('\n')[0].slice(0, 80)}; press Refresh to retry` };
}

async function defaultBase(top) {
  for (const [base, ref] of [['origin/main', 'refs/remotes/origin/main'], ['origin/master', 'refs/remotes/origin/master'],
    ['main', 'refs/heads/main'], ['master', 'refs/heads/master']]) {
    const tip = await commitOf(ref, top);
    if (tip === undefined) return { note: RETRY };
    if (tip) return { base, ref };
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
      const sized = await run('git', ['cat-file', '-s', s.sha], s.top);
      if (sized === null) return '(git cat-file failed or timed out: reopen the diff to retry.)';
      const size = Number(line(sized));
      if (size > MAX_BLOB) return `(Object ${s.sha}: ${(size / 1048576).toFixed(1)} MB, too large to show here.)\n`;
      const r = await exec('git', ['cat-file', 'blob', s.sha], s.top, 'buffer');
      if (r.e) return '(git cat-file failed or timed out: reopen the diff to retry.)';
      const b = r.out;
      // a binary or non-UTF-8 file would decode lossily, so two different versions could look the same
      const utf16 = (b[0] === 0xff && b[1] === 0xfe) || (b[0] === 0xfe && b[1] === 0xff);
      if (!utf16 && !Buffer.from(b.toString('utf8'), 'utf8').equals(b)) return `(Binary or not UTF-8 text: object ${s.sha}, ${size} bytes.)\n`;
      return decode(b);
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
      const tl = await exec('git', ['rev-parse', '--show-toplevel'], root);
      if (tl.e) return [note(/not a git repository/i.test(tl.err) ? 'Not a git repository' : `git: ${tl.err.split('\n')[0] || 'failed or timed out'}`)];
      const top = line(String(tl.out));
      // the base belongs to the checked-out branch: another branch can have another pull request
      // (a detached HEAD by its commit: each checkout can belong to another pull request)
      let branch = line(await run('git', ['rev-parse', '--symbolic-full-name', 'HEAD'], top));
      if (branch === 'HEAD') branch = line(await run('git', ['rev-parse', 'HEAD'], top));
      let f = found;
      if (!f || f.top !== top || f.branch !== branch) {
        f = { top, branch, ...(await findBase(top)) };
        if (g === generation) found = f;
      }
      if (!f.base) return [note(f.note)];
      // one set of commits for the list and both sides, even if a branch moves meanwhile
      const head = await commitOf('HEAD', top);
      if (!head) return [note(RETRY)];
      // the cache keeps the ref name (gh is the slow part); its commit is read now, so a fetch or rebase shows at once
      const tip = await commitOf(f.ref, top);
      if (!tip) return [note(tip === null ? `${f.base} is gone: press Refresh` : RETRY)];
      const mb = await exec('git', ['merge-base', tip, head], top);
      if (mb.e) {
        if (!missing(mb)) return [note(RETRY)];
        const shallow = line(await run('git', ['rev-parse', '--is-shallow-repository'], top)) === 'true';
        return [note(shallow ? 'Shallow clone: run git fetch --unshallow, then press Refresh' : `No common ancestor with ${f.base}`)];
      }
      const sha = line(String(mb.out));
      // the user's diff settings must not hide changes (ignored submodules, a relative diff)
      const r = await exec('git', ['diff', '--no-ext-diff', '--raw', '-z', '-M', '--no-abbrev', '--ignore-submodules=none',
        '--no-relative', sha, head], top, 'buffer');
      if (r.e) return [note('git diff failed or timed out: press Refresh to retry')];
      const files = parseRaw(r.out);
      describe(`${files.length} files vs ${f.base}${f.hint ? ` (${f.hint})` : ''}`);
      if (!files.length) return [note(`No changes since ${f.base}`)];
      return files.map(x => {
        if (x.bad) return note(`${x.code}  (a file name that is not UTF-8: open it with git)`);
        const item = new vscode.TreeItem(path.basename(x.path));
        item.resourceUri = vscode.Uri.file(path.join(top, x.path));
        item.description = `${x.code}  ${path.dirname(x.path) === '.' ? '' : path.dirname(x.path)}`;
        const mode = x.oldMode !== x.newMode && !ZERO.test(x.oldMode) && !ZERO.test(x.newMode) ? `, mode ${x.oldMode} -> ${x.newMode}` : '';
        item.tooltip = `${x.code} ${x.old !== x.path ? x.old + ' -> ' : ''}${x.path}${mode}`;
        // both sides are the committed versions: what the pull request shows
        const left = side(top, x.oldSha, x.oldMode, x.old);
        const right = side(top, x.newSha, x.newMode, x.path);
        item.command = { command: 'vscode.diff', title: 'Open diff', arguments: [left, right, `${path.basename(x.path)} (${f.base}...HEAD${mode})`] };
        return item;
      });
    },
  };
  view = vscode.window.createTreeView('droidLite.branchChanges', { treeDataProvider: provider });
  ctx.subscriptions.push(view,
    vscode.commands.registerCommand('droidLite.refreshBranchChanges', () => { generation++; found = null; changed.fire(); }),
    vscode.window.onDidChangeWindowState(s => s.focused && changed.fire()));
}

module.exports = { register, parseRaw, pickRemotes, decode, env, commitOf };
