//! Which declaration a name means, read from the code around it like a compiler front end does,
//! without a compiler: locals and parameters first, then members of the implicit receivers (the
//! enclosing classes and `apply` / `with` / `run` lambdas, with their supertypes and companions),
//! then imports (explicit, aliases, `*`), the file's package and nested classes. A `receiver.name`
//! is looked up in the receiver's type, which is read from declarations (`val x: T`, `val x = T()`,
//! `by viewModels<T>()`, a function's return type, `it` of `let` / `forEach` / `update`, casts),
//! then in the extension functions visible in the file. Overloads are told apart by their number
//! of arguments and named arguments. A call through a subclass that overrides counts as a use of
//! the overridden declaration too.
//!
//! The work is per file and on demand: a [`Resolver`] reads the files it needs (open tabs first)
//! and caches what it learned for one job. The app runs it on its one background worker.

use crate::accessors::{
    Access, Role, default_accessors, is_boolean, is_form, java_role, plain_type,
};
use crate::index::Index;
use crate::kotlin::{Decl, FileSyms, Kind, scan_file};
use crate::lexer::{Tok, Token, lex, lex_names};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

/// A declaration: its file and the offset of its name.
pub type DeclRef = (PathBuf, usize);

/// What a name at a place means.
#[derive(Clone, Debug, PartialEq)]
pub enum Res {
    /// Project declarations (more than one when the code cannot tell overloads apart, or an
    /// import names every overload).
    Decls(Vec<DeclRef>),
    /// A local variable, parameter or lambda parameter declared at this offset of the same file.
    Local(usize),
    /// A member of a library type called on a value of that type (`manager.requestLocationUpdates(…)`
    /// with `manager: LocationManager`, or `name.trim()` on a Kotlin `String`): never a project
    /// declaration of the same name.
    Lib(LibCall),
    /// Not a project declaration (a library), or not found.
    None,
}

/// A library member call, as far as the code tells: enough to find the exact declaration in the
/// library's (or the Android SDK's) source.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LibCall {
    /// The receiver's type: its simple name, and its qualified name when an import gives it.
    pub class: String,
    pub qualified: Option<String>,
    /// Packages the file imports with `*` (where an unqualified `class` may live).
    pub stars: Vec<String>,
    pub member: String,
    /// The arguments of a call (None: not called, e.g. a property): each argument's type by
    /// simple name, then its supertypes when it is a project type (a library type's are read from
    /// its source when needed), or an empty list when its type is not known.
    pub args: Option<Vec<Vec<String>>>,
    /// The receiver is a Kotlin built-in type (String, List, Int…): its member or standard
    /// library extension, whose sources are not read; never a project declaration.
    pub builtin: bool,
    /// Called in a Java file: a Java caller widens numbers further (`int` to `float`).
    pub java: bool,
    /// Reached through a project class's library supertype (`finish()` in an Activity, or
    /// `tracker.x` on a LocationManager subclass): when the library has no such member it may be
    /// a function of the project or the standard library, found by name as before. For a chain,
    /// a possible extension at the use site makes a lone library member uncertain.
    pub fallback: bool,
    /// The receiver is the value this library call returns (`x.toUrl().resolve(…)`, or a local
    /// set from it): its class is read from that call's declaration first.
    pub via: Option<Box<LibCall>>,
    /// Project declarations the resolver found before trying the library return type.
    pub fallback_decls: Vec<DeclRef>,
    /// The qualified name of a top-level function at a chain's origin.
    pub top_level: Option<String>,
    pub chain_package: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
enum Ty {
    Decl(DeclRef),
    /// A type that is not in the project (`String`, `List<User>`), by simple name.
    Lib(String, Vec<Ty>),
    /// A type parameter or anything: matches every receiver.
    Any,
    /// A type parameter with more than one bound (`where T : A, T : B`): has the members of each.
    All(Vec<Ty>),
}

impl Ty {
    fn arg(&self, i: usize) -> Option<Ty> {
        match self {
            Ty::Lib(_, a) => a.get(i).cloned(),
            _ => None,
        }
    }
    fn lib(&self) -> Option<&str> {
        match self {
            Ty::Lib(n, _) => Some(n),
            _ => None,
        }
    }
}

/// A local declaration: `val x`, a parameter, a lambda parameter, a `for` or `catch` variable.
#[derive(Debug)]
struct Local {
    name: String,
    at: usize,
    scope: Range<usize>,
    ty: Option<String>,
    /// Token index where its initializer starts (`= expr`), or the iterable of a `for`.
    init: Option<usize>,
    for_in: bool,
    /// Token index of the `{` of the lambda it is a parameter of, and its position.
    lambda: Option<(usize, usize)>,
    /// Destructured (`(a, b) ->`, `val (a, b) =`, `for ((a, b) in …)`): which component it is.
    component: Option<usize>,
    /// A function inside a function; `ty` and `init` are what it returns.
    fun: bool,
}

struct Imports {
    /// Simple name (or alias) -> qualified names.
    named: HashMap<String, Vec<String>>,
    /// `pkg.*` prefixes, without the `*`.
    stars: Vec<String>,
}

/// One file, read once per job.
pub struct FileInfo {
    pub path: PathBuf,
    pub text: Arc<str>,
    pub syms: FileSyms,
    toks: Vec<Token>,
    /// For each `(`, `[`, `{` its closing token, and back.
    pairs: Vec<u32>,
    /// Body (`{ … }`) of each class, by declaration index.
    bodies: HashMap<usize, Range<usize>>,
    locals: Vec<Local>,
    /// Byte ranges of the KDoc comments that may hold a `[name]` link.
    kdocs: Vec<Range<usize>>,
    imports: Imports,
    java: bool,
    /// The text has `JvmName`: a property may have Java accessor names of its own.
    jvm_names: bool,
    /// [`FileInfo::spells`] answers, so a file's text is scanned once per class name.
    spelled: std::sync::Mutex<HashMap<String, bool>>,
}

const NONE: u32 = u32::MAX;

impl FileInfo {
    pub fn new(path: &Path, text: Arc<str>) -> FileInfo {
        let syms = scan_file(path, &text);
        let java = path.extension().is_some_and(|e| e == "java");
        let all = if java { lex(&text) } else { lex_names(&text) };
        // the KDoc comments with a `[` in them: Find usages reads their links
        let kdocs = all
            .iter()
            .filter(|t| !java && t.kind == Tok::Comment)
            .map(|t| t.range.clone())
            // (a `/***` banner is no KDoc)
            .filter(|r| {
                let c = &text[r.clone()];
                c.starts_with("/**") && !c.starts_with("/***") && c.contains('[')
            })
            .collect();
        let toks: Vec<Token> = all.into_iter().filter(|t| t.kind != Tok::Comment).collect();
        let mut pairs = vec![NONE; toks.len()];
        let mut stack = Vec::new();
        // a string with templates: its first piece pairs with its last, so a walk over an
        // expression steps over the code in it
        let mut strings = Vec::new();
        let piece = |i: usize, end: &str| toks[i].kind == Tok::Str && text[toks[i].range.clone()].ends_with(end);
        for (i, t) in toks.iter().enumerate() {
            let s = &text[t.range.clone()];
            if t.kind == Tok::Str && !java {
                let on = s.starts_with('}') || i > 1 && piece(i - 2, "$") && toks[i - 1].range.end == t.range.start;
                let more = piece(i, "$") || piece(i, "${");
                if !on && more {
                    strings.push((i, stack.len()));
                } else if on
                    && !more
                    && let Some((o, open)) = strings.pop()
                {
                    pairs[o] = i as u32;
                    pairs[i] = o as u32;
                    stack.truncate(open); // a bracket left open in the string ends with it
                }
                continue;
            }
            match s {
                "(" | "[" | "{" => stack.push(i),
                ")" | "]" | "}" => {
                    if let Some(o) = stack.pop() {
                        pairs[o] = i as u32;
                        pairs[i] = o as u32;
                    }
                }
                _ => {}
            }
        }
        let jvm_names = text.contains("JvmName");
        let mut f = FileInfo {
            path: path.to_path_buf(),
            text,
            syms,
            toks,
            pairs,
            bodies: HashMap::new(),
            locals: Vec::new(),
            kdocs,
            imports: Imports {
                named: HashMap::new(),
                stars: Vec::new(),
            },
            java,
            jvm_names,
            spelled: Default::default(),
        };
        f.bodies = f.class_bodies();
        f.imports = f.read_imports(false);
        f.locals = f.read_locals();
        f
    }

    /// Whether the text has `word` as a whole word (remembered per word).
    fn spells(&self, word: &str) -> bool {
        let mut m = self.spelled.lock().unwrap_or_else(|e| e.into_inner());
        *m.entry(word.to_string())
            .or_insert_with(|| has_word(&self.text, word))
    }

    fn t(&self, i: usize) -> &str {
        self.toks.get(i).map_or("", |t| &self.text[t.range.clone()])
    }
    /// Whether tokens `i` and `i + 1` are the arrow `->`: the lexer makes each its own token.
    fn arrow(&self, i: usize) -> bool {
        self.t(i) == "-" && self.t(i + 1) == ">" && self.end(i) == self.start(i + 1)
    }
    fn kind(&self, i: usize) -> Option<Tok> {
        self.toks.get(i).map(|t| t.kind)
    }
    fn start(&self, i: usize) -> usize {
        self.toks.get(i).map_or(self.text.len(), |t| t.range.start)
    }
    fn end(&self, i: usize) -> usize {
        self.toks.get(i).map_or(self.text.len(), |t| t.range.end)
    }
    fn pair(&self, i: usize) -> Option<usize> {
        self.pairs
            .get(i)
            .filter(|&&p| p != NONE)
            .map(|&p| p as usize)
    }
    /// The other end of the string with templates that token `i` is the first or last piece of.
    fn string_pair(&self, i: usize) -> Option<usize> {
        self.pair(i).filter(|_| self.kind(i) == Some(Tok::Str))
    }
    /// The token that starts at byte `at`.
    pub fn tok_at(&self, at: usize) -> Option<usize> {
        let i = self.toks.partition_point(|t| t.range.start < at);
        (self.start(i) == at).then_some(i)
    }
    /// For the name a `fun`, `val` or `var` declares at byte `at` (or one backtick before it)
    /// right in the body of an `object :` expression, when this file's declarations do not know
    /// it: only that declaration. Its calls go through the interface, and the same word even in
    /// the object can be another symbol (an overload, a receiver of `with`, a lambda parameter):
    /// a use is missed, none is wrong. None for anything else (Java, a receiver type, a block of
    /// a class or function): the caller keeps its own search.
    pub fn object_member_decl(&self, at: usize) -> Option<usize> {
        let i = self
            .tok_at(at)
            .or_else(|| self.tok_at(at.checked_sub(1)?).filter(|&i| self.t(i).starts_with('`')))?;
        let name = self.name(i);
        let word = name.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_');
        if self.java
            || !word
            || !matches!(self.t(i.checked_sub(1)?), "fun" | "val" | "var")
            || matches!(self.t(i + 1), "." | "?" | "<")
            || self.syms.decls.iter().any(|d| d.name == name && (d.offset == at || d.offset == self.start(i)))
        {
            return None;
        }
        // the `{` around it, with no `(` or `[` still open between (a constructor property, a
        // `when` subject), then back over its supertypes (`: A(), B<C>`) to `object :`
        let open = self.brace_before(i)?;
        if (open + 1..i).any(|j| matches!(self.t(j), "(" | "[") && self.pair(j).is_none_or(|p| p > i)) {
            return None;
        }
        let mut k = open;
        loop {
            k = k.checked_sub(1)?;
            match self.t(k) {
                "object" => break,
                ")" | "]" => k = self.pair(k)?,
                "{" | "}" | "(" | "[" | ";" | "=" | "fun" | "val" | "var" | "class" | "interface" => return None,
                _ => {}
            }
        }
        (self.t(k + 1) == ":" && (k == 0 || self.t(k - 1) != "companion")).then_some(at)
    }
    fn newline_before(&self, i: usize) -> bool {
        i == 0 || self.text[self.end(i - 1)..self.start(i)].contains('\n')
    }
    /// Whether token `i` sits on an `import` line (a name there is a path, never a use).
    fn in_import(&self, mut i: usize) -> bool {
        while i > 0 && !self.newline_before(i) {
            i -= 1;
        }
        self.t(i) == "import"
    }
    fn ident(&self, i: usize) -> bool {
        matches!(self.kind(i), Some(Tok::Ident))
            || self.kind(i) == Some(Tok::Keyword)
                && (matches!(
                    self.t(i),
                    "value" | "data" | "get" | "set" | "field" | "by" | "out" | "in"
                ) || i > 0 && self.t(i - 1) == "." && soft_keyword(self.t(i)))
    }

    /// Token `i` names an argument: `name` in `foo(name = …)`.
    fn is_named_arg(&self, i: usize) -> bool {
        i > 0
            && matches!(self.t(i - 1), "(" | ",")
            && self.t(i + 1) == "="
            && self.t(i + 2) != "="
    }

    /// The byte ranges of the name tokens spelled as one of `names`, as the resolver reads them
    /// (a soft keyword like `value` is a name; strings and comments are none), by spelling:
    /// one walk of the tokens for all of them.
    fn name_ranges(&self, names: &HashSet<&str>) -> HashMap<String, Vec<Range<usize>>> {
        #[cfg(test)]
        NAME_WALKS.with(|n| n.set(n.get() + 1));
        let mut out: HashMap<String, Vec<Range<usize>>> = HashMap::new();
        for i in 0..self.toks.len() {
            if self.ident(i) && names.contains(self.name(i)) {
                out.entry(self.name(i).to_string())
                    .or_default()
                    .push(self.toks[i].range.clone());
            }
        }
        out
    }
    fn name(&self, i: usize) -> &str {
        self.t(i).trim_matches('`')
    }

    /// The declaration the KDoc comment that ends at byte `end` documents: the next one, with
    /// only annotations, modifiers, its keyword, type parameters and receiver type between. None
    /// for a comment over a statement, a parameter, a constructor or `package`, or with another
    /// KDoc comment after it.
    fn documented(&self, end: usize) -> Option<usize> {
        let (di, d) = self.syms.decls.iter().enumerate().filter(|(_, d)| d.offset >= end).min_by_key(|(_, d)| d.offset)?;
        if self.text[end..d.offset].contains("/**") {
            return None;
        }
        let to = self.toks.partition_point(|t| t.range.start < d.offset);
        let mut i = self.toks.partition_point(|t| t.range.start < end);
        while i < to {
            if self.kind(i) == Some(Tok::Annotation) {
                i += 1;
                // `@get:Name`, `@a.b.Name`
                if self.t(i) == ":" {
                    i += 2;
                }
                while self.t(i) == "." {
                    i += 2;
                }
                if self.t(i) == "(" {
                    i = self.pair(i)? + 1;
                }
            } else if MODIFIERS.contains(&self.t(i)) {
                i += 1;
            } else {
                break;
            }
        }
        // an enum entry has no keyword
        if i >= to {
            return (i == to).then_some(di);
        }
        let keyword = |k: usize| matches!(self.t(k), "fun" | "val" | "var" | "class" | "interface" | "object" | "typealias");
        let other = |k: usize| keyword(k) || matches!(self.t(k), "(" | ")" | "{" | "}" | "=" | ";" | "constructor" | "package" | "import");
        (keyword(i) && !(i + 1..to).any(other)).then_some(di)
    }

    /// Each class from its name to the end of its body (or of its header when it has none):
    /// the constructor's parameters and nested classes are in it.
    fn class_bodies(&self) -> HashMap<usize, Range<usize>> {
        let mut out = HashMap::new();
        for (di, d) in self.syms.decls.iter().enumerate() {
            if !d.kind.is_type() || d.kind == Kind::TypeAlias {
                continue;
            }
            let Some(mut i) = self.tok_at(d.offset) else {
                continue;
            };
            i += 1;
            let mut depth = 0i32;
            let mut end = d.offset + d.name.len();
            while i < self.toks.len() {
                match self.t(i) {
                    "(" | "[" => {
                        if let Some(e) = self.pair(i) {
                            end = self.end(e);
                            i = e + 1;
                            continue;
                        }
                    }
                    "<" => depth += 1,
                    ">" => depth -= 1,
                    "{" if depth <= 0 => {
                        if let Some(e) = self.pair(i) {
                            end = self.end(e);
                        }
                        break;
                    }
                    "}" | ";" | "=" if depth <= 0 => break,
                    _ if depth <= 0
                        && self.newline_before(i)
                        && !matches!(self.t(i), ":" | "," | "where")
                        && !matches!(self.t(i - 1), ":" | ",") =>
                    {
                        break;
                    }
                    _ => {}
                }
                end = self.end(i);
                i += 1;
            }
            out.insert(di, d.offset..end);
        }
        out
    }

    fn read_imports(&self, chain: bool) -> Imports {
        let mut im = Imports {
            named: HashMap::new(),
            stars: Vec::new(),
        };
        let mut i = 0;
        while i < self.toks.len() {
            if self.t(i) != "import" || !(self.newline_before(i) || chain && i > 0 && self.t(i - 1) == ";") {
                i += 1;
                continue;
            }
            i += 1;
            if self.t(i) == "static" {
                i += 1;
            }
            let mut parts = Vec::new();
            while i < self.toks.len() && !self.newline_before(i)
                || parts.is_empty() && i < self.toks.len()
            {
                match self.t(i) {
                    "." => {}
                    ";" if !chain => {}
                    "*" => parts.push("*".to_string()),
                    "as" => break,
                    _ if self.ident(i) || self.kind(i) == Some(Tok::Keyword) => {
                        parts.push(self.name(i).to_string())
                    }
                    _ => break,
                }
                i += 1;
                if i < self.toks.len() && self.newline_before(i) {
                    break;
                }
            }
            let alias = (self.t(i) == "as").then(|| self.name(i + 1).to_string());
            if parts.last().is_some_and(|p| p == "*") {
                parts.pop();
                im.stars.push(parts.join("."));
            } else if let Some(last) = parts.last() {
                let key = alias.unwrap_or_else(|| last.clone());
                im.named.entry(key).or_default().push(parts.join("."));
            }
        }
        im
    }

    /// The token range a statement or expression that starts at `i` runs over: to the end of the
    /// line unless the next line goes on with an operator, at bracket depth 0.
    fn expr_end(&self, i: usize, limit: usize) -> usize {
        let mut j = i;
        while j < limit.min(self.toks.len()) {
            match self.t(j) {
                "(" | "[" | "{" => match self.pair(j) {
                    Some(p) => {
                        j = p + 1;
                        continue;
                    }
                    None => return j,
                },
                ")" | "]" | "}" | ";" => return j,
                "," if !self.java => return j,
                _ => {}
            }
            if j > i
                && self.newline_before(j)
                && !matches!(
                    self.t(j),
                    "." | "?" | ":" | "+" | "-" | "*" | "/" | "&" | "|" | "=" | "as"
                )
                && !matches!(self.t(j - 1), "." | "=" | "(" | "," | "+" | "-" | "&" | "|")
                && !(j > 1 && self.arrow(j - 2))
            {
                return j;
            }
            j = self.string_pair(j).filter(|&p| p > j).unwrap_or(j) + 1;
        }
        j
    }

    /// Innermost `{ … }` (token indexes) around token `i`.
    fn block_around(&self, i: usize) -> Option<(usize, usize)> {
        let j = self.brace_before(i)?;
        Some((j, self.pair(j)?))
    }

    /// The innermost `{` before token `i` that is not closed before it (closed or not after it).
    fn brace_before(&self, i: usize) -> Option<usize> {
        let mut j = i;
        let mut depth = 0;
        while j > 0 {
            j -= 1;
            match self.t(j) {
                "}" | ")" | "]" => {
                    if let Some(p) = self.pair(j) {
                        j = p;
                        continue;
                    }
                    depth += 1;
                }
                "{" => {
                    if depth == 0 {
                        return Some(j);
                    }
                    depth -= 1;
                }
                _ => {}
            }
        }
        None
    }

    fn scope_of(&self, i: usize) -> Range<usize> {
        match self.block_around(i) {
            Some((_, e)) => self.start(i)..self.end(e),
            None => self.start(i)..self.text.len(),
        }
    }

    fn local_extension_in_scope(&self, name: &str, site: usize) -> bool {
        (1..site).filter(|&i| self.name(i) == name && self.t(i - 1) == "." && self.t(i + 1) == "(")
            .any(|i| (0..i - 1).rev()
                .find(|&j| matches!(self.t(j), "fun" | "{" | "}" | "=" | ";"))
                .is_some_and(|j| self.t(j) == "fun" && self.scope_of(j).contains(&self.start(site))))
    }

    fn chain_in_lambda(&self, site: usize) -> bool {
        (0..site).rev().any(|open| {
            if self.t(open) != "{" || self.pair(open).is_some_and(|c| c < site) {
                return false;
            }
            let at = self.start(open);
            if self.syms.decls.iter().any(|d| d.body.as_ref().is_some_and(|b| b.start == at))
                || self.pair(open).is_some_and(|c| self.bodies.values().any(|b|
                    b.start < at && b.end == self.end(c)))
            {
                return false;
            }
            let prev = open.saturating_sub(1);
            !matches!(self.t(prev), "else" | "try" | "finally" | "do" | "init" | "when")
                && !(self.t(prev) == ")" && self.pair(prev).and_then(|o| o.checked_sub(1))
                    .is_some_and(|k| matches!(self.t(k), "if" | "while" | "for" | "when" | "catch")))
        })
    }

    fn chain_dispatch_competes(&self, site: usize, competes: impl Fn(&Decl) -> bool) -> bool {
        self.classes_at(self.start(site)).into_iter().any(|i| !self.syms.decls[i].supers.is_empty())
            || self.syms.decls.iter().any(|d| d.name == self.name(site) && competes(d))
    }

    fn chain_may_refine(&self, site: usize, declaration: usize) -> bool {
        if self.java {
            return false;
        }
        if let Some(body) = self.fun_at(self.start(site)).and_then(|i| self.syms.decls[i].body.as_ref()) {
            let start = self.toks.partition_point(|t| t.range.start < body.start);
            let end = self.toks.partition_point(|t| t.range.start < body.end);
            if (start..end).any(|i| matches!(self.t(i), "is" | "!is" | "as")) {
                return true; // The receiver use itself is inside this body.
            }
        }
        let from = self.toks.partition_point(|t| t.range.start <= declaration);
        // Every earlier use of the local is a plain `a.hashCode()` / `a.toString()` (a member of
        // `Any` wins over an extension, unless the file imports one by that name): nothing passed
        // it to a contract. Any other use keeps the rule below: an argument, `(a)`, another call or
        // even a property read (a library extension, also a getter, may have a contract on its
        // receiver, `this@f is T`).
        let imported = self.read_imports(true).named;
        let shown = |i: usize| {
            let dot = match (self.t(i + 1), self.t(i + 2)) {
                (".", _) => i + 1,
                ("?", ".") => i + 2,
                _ => return false,
            };
            let (name, open) = (dot + 1, dot + 2);
            let after = open + 2;
            matches!(self.t(name), "hashCode" | "toString")
                && !imported.contains_key(self.t(name))
                && self.t(open) == "(" && self.t(open + 1) == ")"
                && !matches!(self.t(after), "{" | "@") && !self.ident(after) && self.t(after + 1) != "@"
                && self.kind(after) != Some(Tok::Annotation)
        };
        if (from..site).filter(|&i| self.name(i) == self.name(site)).all(shown) {
            return false;
        }
        (from..site).filter(|&i| self.name(i) == self.name(site)).any(|i| {
            // An earlier argument may be passed to a contract, including in a condition or guard.
            (from..i).rev().any(|k| self.t(k) == "(" && !self.newline_before(k)
                    && (self.ident(k - 1) || matches!(self.t(k - 1), ">" | ")" | "]" | "if" | "while" | "when"))
                    && self.pair(k).is_none_or(|end| end > i))
        })
    }

    fn read_locals(&self) -> Vec<Local> {
        let members: HashSet<usize> = self.syms.decls.iter().map(|d| d.offset).collect();
        let mut out = Vec::new();
        let type_until = |f: &FileInfo, mut j: usize, stop: &[&str]| -> (String, usize) {
            let a = j;
            let mut depth = 0;
            while j < f.toks.len() {
                let w = f.t(j);
                if depth == 0 && (stop.contains(&w) || f.newline_before(j) && j > a) {
                    break;
                }
                match w {
                    "(" | "<" => depth += 1,
                    ">" if j > a && f.arrow(j - 1) => {}
                    ")" | ">" => {
                        if depth == 0 {
                            break;
                        }
                        depth -= 1
                    }
                    _ => {}
                }
                j += 1;
            }
            let s = if j > a {
                f.text[f.start(a)..f.end(j - 1)].to_string()
            } else {
                String::new()
            };
            (s, j)
        };
        // parameters of every function, with the function's body as their scope
        for d in &self.syms.decls {
            if let Some(b) = &d.body {
                for p in &d.params {
                    out.push(Local {
                        name: p.name.clone(),
                        at: p.offset as usize,
                        scope: p.offset as usize..b.end,
                        ty: Some(p.ty.clone()),
                        init: None,
                        for_in: false,
                        lambda: None,
                        component: None,
                        fun: false,
                    });
                }
            }
            // plain constructor parameters: seen by the header, property initializers and init
            // blocks, not by functions, accessors or nested classes
            if d.kind.is_type() && !self.java {
                let ci = self
                    .syms
                    .decls
                    .iter()
                    .position(|x| std::ptr::eq(x, d))
                    .unwrap_or(0);
                let end = self.bodies.get(&ci).map_or(d.offset, |r| r.end);
                let hidden = self.hidden_from_constructor(ci, end);
                for p in d.params.iter().filter(|p| p.mutable.is_none()) {
                    let mut from = p.offset as usize;
                    for h in hidden.iter().chain(std::iter::once(&(end..end))) {
                        if h.end <= from {
                            continue;
                        }
                        if h.start > from {
                            out.push(Local {
                                name: p.name.clone(),
                                at: p.offset as usize,
                                scope: from..h.start,
                                ty: Some(p.ty.clone()),
                                init: None,
                                for_in: false,
                                lambda: None,
                                component: None,
                                fun: false,
                            });
                        }
                        from = h.end;
                    }
                }
            }
        }
        let n = self.toks.len();
        let mut i = 0;
        while i < n {
            let w = self.t(i);
            if self.java {
                // `Type name =`, `Type name;`, `Type name :` (for-each), inside a method body
                if self.ident(i)
                    && self.ident(i + 1)
                    && matches!(self.t(i + 2), "=" | ";" | ":" | ",")
                    && !members.contains(&self.start(i + 1))
                    && self.block_around(i).is_some()
                    && (i == 0
                        || matches!(self.t(i - 1), "{" | ";" | "(" | "}" | "final" | ">" | "]"))
                    && !matches!(self.t(i), "return" | "throw" | "new" | "else")
                {
                    out.push(Local {
                        name: self.name(i + 1).to_string(),
                        at: self.start(i + 1),
                        scope: self.scope_of(i + 1),
                        ty: Some(self.t(i).to_string()),
                        init: (self.t(i + 2) == "=").then_some(i + 3),
                        for_in: self.t(i + 2) == ":",
                        lambda: None,
                        component: None,
                        fun: false,
                    });
                }
                i += 1;
                continue;
            }
            match w {
                "val" | "var" => {
                    let j = i + 1;
                    if self.t(j) == "(" {
                        // destructuring
                        let e = self.pair(j).unwrap_or(j);
                        let init = (self.t(e + 1) == "=").then_some(e + 2);
                        let mut n = 0;
                        for k in j + 1..e {
                            if self.t(k) == "," {
                                n += 1;
                            }
                            if self.ident(k) && matches!(self.t(k + 1), "," | ")" | ":") {
                                out.push(Local {
                                    name: self.name(k).to_string(),
                                    at: self.start(k),
                                    scope: self.scope_of(k),
                                    ty: None,
                                    init,
                                    for_in: false,
                                    lambda: None,
                                    component: Some(n),
                                    fun: false,
                                });
                            }
                        }
                    } else if self.ident(j)
                        && !members.contains(&self.start(j))
                        && self.block_around(j).is_some()
                    {
                        let (ty, after) = if self.t(j + 1) == ":" {
                            let (t, a) = type_until(self, j + 2, &["=", "by", "{", "}", ";"]);
                            (Some(t), a)
                        } else {
                            (None, j + 1)
                        };
                        let init = match self.t(after) {
                            "=" => Some(after + 1),
                            "by" => Some(after),
                            _ => None,
                        };
                        // a `val` in the parameter list of a `for`
                        out.push(Local {
                            name: self.name(j).to_string(),
                            at: self.start(j),
                            scope: self.scope_of(j),
                            ty,
                            init,
                            for_in: false,
                            lambda: None,
                            component: None,
                            fun: false,
                        });
                    }
                }
                "for" if self.t(i + 1) == "(" => {
                    let close = self.pair(i + 1).unwrap_or(i + 1);
                    let in_at = (i + 2..close).find(|&k| self.t(k) == "in");
                    if let Some(in_at) = in_at {
                        let body_end = if self.t(close + 1) == "{" {
                            self.pair(close + 1)
                                .map_or(self.text.len(), |e| self.end(e))
                        } else {
                            self.scope_of(i).end
                        };
                        // `for ((a, b) in …)`: components of each element
                        let parts = self.t(i + 2) == "(";
                        let mut n = 0;
                        for k in i + 2..in_at {
                            if self.t(k) == "," {
                                n += 1;
                            }
                            if self.ident(k) && matches!(self.t(k + 1), "," | ")" | "in" | ":") {
                                out.push(Local {
                                    name: self.name(k).to_string(),
                                    at: self.start(k),
                                    scope: self.start(k)..body_end,
                                    ty: (self.t(k + 1) == ":").then(|| self.t(k + 2).to_string()),
                                    init: Some(in_at + 1),
                                    for_in: in_at == k + 1 || parts,
                                    lambda: None,
                                    component: parts.then_some(n),
                                    fun: false,
                                });
                            }
                        }
                    }
                }
                "catch" if self.t(i + 1) == "(" && self.ident(i + 2) && self.t(i + 3) == ":" => {
                    let close = self.pair(i + 1).unwrap_or(i + 4);
                    let end = self
                        .pair(close + 1)
                        .map_or(self.text.len(), |e| self.end(e));
                    out.push(Local {
                        name: self.name(i + 2).to_string(),
                        at: self.start(i + 2),
                        scope: self.start(i + 2)..end,
                        ty: Some(self.t(i + 4).to_string()),
                        init: None,
                        for_in: false,
                        lambda: None,
                        component: None,
                        fun: false,
                    });
                }
                "fun" => {
                    // a local function's parameters (members' are in `syms`)
                    let mut j = i + 1;
                    while j < n && self.t(j) != "(" && self.t(j) != "{" && j < i + 12 {
                        j += 1;
                    }
                    if self.t(j) == "(" && !members.contains(&self.start(j - 1)) {
                        let close = self.pair(j).unwrap_or(j);
                        let mut k = close + 1;
                        while k < n && !matches!(self.t(k), "{" | "=") && !self.newline_before(k) {
                            k += 1;
                        }
                        let end = match self.t(k) {
                            "{" => self.pair(k).map_or(self.text.len(), |e| self.end(e)),
                            "=" => {
                                let e = self.expr_end(k + 1, n);
                                if e > k + 1 { self.end(e - 1) } else { self.scope_of(i).end }
                            }
                            _ => self.scope_of(i).end,
                        };
                        // `fun Recv.name()` is called after a dot, a member of `object : X { }`
                        // from outside too: neither is a plain local name
                        // (nor is the one in an enum entry: `A { override fun f() }`)
                        let mut words = (0..i).rev().take_while(|&k| self.kind(k) == Some(Tok::Keyword));
                        if j > i + 1
                            && !words.any(|k| self.t(k) == "override")
                            && self.ident(j - 1)
                            && self.t(j - 2) != "."
                            && self.block_around(i).is_some_and(|(o, _)| !self.is_class_body(o))
                        {
                            let (mut ty, mut init) = (None, None);
                            // (a type parameter of its own has no type here)
                            if self.t(i + 1) != "<" {
                                if self.t(close + 1) == ":" {
                                    ty = Some(type_until(self, close + 2, &["=", "{"]).0);
                                } else if self.t(close + 1) == "=" {
                                    init = Some(close + 2);
                                }
                            }
                            out.push(Local {
                                name: self.name(j - 1).to_string(),
                                at: self.start(j - 1),
                                scope: self.scope_of(j - 1),
                                ty,
                                init,
                                for_in: false,
                                lambda: None,
                                component: None,
                                fun: true,
                            });
                        }
                        let mut depth = 0;
                        for p in j + 1..close {
                            match self.t(p) {
                                "(" | "<" | "[" => depth += 1,
                                ">" if self.arrow(p - 1) => {}
                                ")" | ">" | "]" => depth -= 1,
                                _ => {}
                            }
                            if depth == 0
                                && self.ident(p)
                                && self.t(p + 1) == ":"
                                && matches!(self.t(p - 1), "(" | ",")
                            {
                                let (ty, _) = type_until(self, p + 2, &[",", "=", ")"]);
                                out.push(Local {
                                    name: self.name(p).to_string(),
                                    at: self.start(p),
                                    scope: self.start(p)..end,
                                    ty: Some(ty),
                                    init: None,
                                    for_in: false,
                                    lambda: None,
                                    component: None,
                                    fun: false,
                                });
                            }
                        }
                    }
                }
                "{" => {
                    // lambda parameters: `{ a, (b, c), d: T -> … }`
                    if let Some(close) = self.pair(i)
                        && !self.is_when_block(i)
                    {
                        let mut k = i + 1;
                        let mut names = Vec::new();
                        let mut pos = 0;
                        // inside `( … )`: the component of the destructured parameter
                        let mut part: Option<usize> = None;
                        let mut ok = false;
                        while k < close {
                            match self.t(k) {
                                "-" if self.arrow(k) => {
                                    ok = true;
                                    break;
                                }
                                "," => match part.as_mut() {
                                    Some(n) => *n += 1,
                                    None => pos += 1,
                                },
                                "(" => part = Some(0),
                                ")" => part = None,
                                ":" => {
                                    // a typed parameter: skip its type (`Map<K, V>`, `(A) -> B`)
                                    k += 1;
                                    let mut depth = 0;
                                    while k < close {
                                        match self.t(k) {
                                            "<" | "(" => depth += 1,
                                            ">" if self.arrow(k - 1) => {}
                                            ">" | ")" if depth > 0 => depth -= 1,
                                            ")" if part.is_some() => break,
                                            "," if depth == 0 => break,
                                            "-" if depth == 0 && self.arrow(k) => break,
                                            _ => {}
                                        }
                                        k += 1;
                                    }
                                    continue;
                                }
                                _ if self.ident(k) || self.t(k) == "_" => {
                                    names.push((k, pos, part))
                                }
                                _ => break,
                            }
                            k += 1;
                        }
                        if ok && !names.is_empty() {
                            for (k, pos, part) in names {
                                let typed = self.t(k + 1) == ":";
                                out.push(Local {
                                    name: self.name(k).to_string(),
                                    at: self.start(k),
                                    scope: self.start(k)..self.end(close),
                                    ty: typed.then(|| self.t(k + 2).to_string()),
                                    init: None,
                                    for_in: false,
                                    lambda: Some((i, pos)),
                                    component: part,
                                    fun: false,
                                });
                            }
                        }
                    }
                }
                _ => {}
            }
            i += 1;
        }
        out
    }

    /// Byte ranges inside class `ci` (which ends at `end`) where its plain constructor
    /// parameters are not seen: member functions, property accessors and nested classes. Sorted.
    fn hidden_from_constructor(&self, ci: usize, end: usize) -> Vec<Range<usize>> {
        let start = self.syms.decls[ci].offset;
        let mut out: Vec<Range<usize>> = Vec::new();
        for (ei, e) in self.syms.decls.iter().enumerate() {
            if ei == ci || e.offset <= start || e.offset >= end {
                continue;
            }
            if e.kind == Kind::Fun
                && let Some(b) = &e.body
            {
                out.push(e.offset..b.end);
            } else if e.kind.is_type()
                && let Some(b) = self.bodies.get(&ei)
            {
                out.push(b.clone());
            }
        }
        // `get() = …`, `set(v) { … }`
        let (a, b) = (
            self.toks.partition_point(|t| t.range.start < start),
            self.toks.partition_point(|t| t.range.start < end),
        );
        for k in a..b {
            if matches!(self.t(k), "get" | "set")
                && self.t(k + 1) == "("
                && self.t(k - 1) != "."
                && let Some(c) = self.pair(k + 1)
            {
                let last = match self.t(c + 1) {
                    "{" => self.pair(c + 1),
                    "=" => Some(self.expr_end(c + 2, self.toks.len()).saturating_sub(1)),
                    _ => None,
                };
                if let Some(l) = last {
                    out.push(self.start(k)..self.end(l));
                }
            }
        }
        out.sort_by_key(|r| r.start);
        out
    }

    /// `when (x) {` or `when {`: its `{ A -> … }` are branches, not lambda parameters.
    fn is_when_block(&self, open: usize) -> bool {
        if open == 0 {
            return false;
        }
        let p = open - 1;
        self.t(p) == "when"
            || self.t(p) == ")"
                && self
                    .pair(p)
                    .is_some_and(|o| o > 0 && self.t(o - 1) == "when")
    }

    /// The local declaration of `name` visible at byte `at`, innermost first. A local function
    /// is one only for a `call` (or `::name`) whose `args` it takes, and only when no variable
    /// of that name is visible: which of the two a call means needs types.
    fn local(&self, name: &str, at: usize, call: bool, args: Option<&Args>) -> Option<&Local> {
        self.locals
            .iter()
            .filter(|l| l.name == name && l.scope.contains(&at) && l.at <= at)
            .filter(|l| match l.fun {
                true => l.at == at || call && args.is_none_or(|a| self.takes(l, a.count)),
                false => !self.in_own_value(l, at),
            })
            .max_by_key(|l| (!l.fun || l.at == at, l.at))
    }

    /// Whether the local function `l` can be called with `n` arguments.
    fn takes(&self, l: &Local, n: usize) -> bool {
        let Some((open, close)) = self.tok_at(l.at).and_then(|i| Some((i + 1, self.pair(i + 1)?))) else {
            return true;
        };
        let vararg = (open..close).any(|k| self.t(k) == "vararg");
        let list = self.start(open)..self.start(close);
        let params: Vec<usize> = self
            .locals
            .iter()
            .filter(|p| list.contains(&p.at) && !p.fun && p.lambda.is_none() && p.init.is_none())
            .filter_map(|p| self.tok_at(p.at))
            .collect();
        let needed = params.iter().enumerate().filter(|&(k, &p)| {
            let end = params.get(k + 1).copied().unwrap_or(close);
            !(p..end).any(|j| self.t(j) == "=")
        });
        let needed = needed.count();
        if vararg { n >= needed } else { (needed..=params.len()).contains(&n) }
    }

    /// Whether `at` is in the value of the Kotlin variable `l`, where its name is not known yet
    /// (`val room = room()`). Only the line of the value counts, with the brackets opened on it
    /// (`expr_end` steps over them): a later line is a statement of its own more often than not.
    fn in_own_value(&self, l: &Local, at: usize) -> bool {
        !self.java
            && l.init.filter(|&i| self.start(i) <= at).is_some_and(|i| {
                let n = self.toks.len();
                let line = (i + 1..n).find(|&k| self.newline_before(k)).unwrap_or(n);
                let e = self.expr_end(i, line);
                e > i && at < self.end(e - 1)
            })
    }

    /// Whether the `{` at token `open` starts the body of a class or an `object : X { }`.
    fn is_class_body(&self, open: usize) -> bool {
        let mut k = open;
        while k > 0 {
            k -= 1;
            match self.t(k) {
                ")" => match self.pair(k) {
                    Some(o) => k = o,
                    None => return false,
                },
                "class" | "object" | "interface" => return true,
                ":" | "," | "." | "<" | ">" | "?" | "by" | "where" => {}
                // a star type argument (`Base<List<*>>`), not a product
                "*" if matches!(self.t(k + 1), ">" | ",") => {}
                _ if self.ident(k) => {}
                _ => return false,
            }
        }
        false
    }

    /// Classes whose body holds `at`, innermost first.
    pub(crate) fn classes_at(&self, at: usize) -> Vec<usize> {
        let mut v: Vec<(usize, usize)> = self
            .bodies
            .iter()
            .filter(|(_, r)| r.start < at && at < r.end)
            .map(|(&i, r)| (i, r.start))
            .collect();
        v.sort_by_key(|&(_, s)| std::cmp::Reverse(s));
        v.into_iter().map(|(i, _)| i).collect()
    }

    pub(crate) fn chain_simple_super(&self, d: &Decl) -> bool {
        !d.supers.is_empty() && self.tok_at(d.offset).is_none_or(|start| {
            (start + 1..self.toks.len())
                .take_while(|&i| !matches!(self.t(i), "{" | "}" | ";"))
                .any(|i| self.t(i - 1) != "." && self.t(i + 1) != "."
                    && d.supers.iter().any(|s| s == self.name(i)))
        })
    }

    fn chain_type(&self, ty: &str, at: usize) -> Option<String> {
        let ty = ty.trim();
        if !ty.split('.').all(|p| p.starts_with(|c: char| c.is_alphabetic() || c == '_')
            && p.chars().all(|c| c.is_alphanumeric() || c == '_'))
        {
            return None;
        }
        let first = ty.split('.').next()?;
        let scopes = self.classes_at(at);
        if !ty.contains('.') && scopes.len() > 1
            && scopes.iter().any(|&i| !self.syms.decls[i].supers.is_empty())
        {
            return None;
        }
        let imports = self.read_imports(true);
        let mut names = HashSet::new();
        for d in self.syms.decls.iter().filter(|d| d.kind.is_type() && d.name == first) {
            let owners = self.classes_at(d.offset);
            if owners.first().is_some_and(|i| !scopes.contains(i)) {
                continue;
            }
            if d.kind == Kind::TypeAlias {
                return None;
            }
            names.insert(std::iter::once(self.syms.package.as_str()).filter(|p| !p.is_empty())
                .chain(owners.iter().rev().map(|&i| self.syms.decls[i].name.as_str()))
                .chain([ty]).collect::<Vec<_>>().join("."));
        }
        if let Some(named) = imports.named.get(first) {
            let [q] = named.as_slice() else { return None };
            if q.rsplit('.').next() != Some(first) {
                return None;
            }
            names.insert(format!("{q}{}", &ty[first.len()..]));
        }
        if ty.contains('.') && first.starts_with(char::is_lowercase) {
            names.insert(ty.to_string());
        }
        (names.len() == 1).then(|| names.into_iter().next()).flatten()
    }

    pub(crate) fn chain_return_type(
        &self, d: &Decl, type_exists: impl FnOnce(&str) -> bool,
    ) -> Option<String> {
        let ty = d.ty.trim();
        let head = ty.split('.').next()?;
        let dotted = ty.contains('.');
        if d.has_annotation("Nullable")
            || self.java && (self.has_postfix_java_array(d.offset) || self.java_generic_method(d))
            || !self.java && self.type_params(d).iter().any(|(p, _)| p == head)
            || self.classes_at(d.offset).iter().any(|&i| {
                let owner = &self.syms.decls[i];
                (self.java || dotted) && !owner.supers.is_empty()
                    || self.java && self.class_has_type_params(owner)
            })
            || dotted && (!self.read_imports(true).stars.is_empty() || type_exists(head)
                || self.syms.decls.iter().any(|d| d.kind.is_type() && d.name == head)
                || self.read_imports(true).named.contains_key(head))
        {
            return None;
        }
        self.chain_type(ty, d.offset)
    }

    pub(crate) fn chain_parameter_descriptor(&self, ty: &str, at: usize) -> Option<String> {
        let ty = ty.trim();
        if let Some(base) = ty.strip_suffix("[]").filter(|_| self.java) {
            return Some(format!("[{}", self.chain_parameter_descriptor(base, at)?));
        }
        if let Some(q) = self.chain_type(ty, at) {
            return Some(format!("L{};", crate::libsrc::class_entry(&q).strip_suffix(".class")?));
        }
        Some(match (self.java, ty) {
            (true, "int") | (false, "Int") => "I",
            (true, "boolean") | (false, "Boolean") => "Z",
            (true, "char") | (false, "Char") => "C",
            (true, "byte") | (false, "Byte") => "B",
            (true, "short") | (false, "Short") => "S",
            (true, "long") | (false, "Long") => "J",
            (true, "float") | (false, "Float") => "F",
            (true, "double") | (false, "Double") => "D",
            (_, "String") => "Ljava/lang/String;",
            (true, "Object") | (false, "Any") => "Ljava/lang/Object;",
            _ => return None,
        }.to_string())
    }

    pub(crate) fn java_generic_method(&self, d: &Decl) -> bool {
        // A plain return type follows the method's type parameters, possibly with annotations.
        let Some(mut end) = self.tok_at(d.offset)
            .and_then(|i| i.checked_sub(2 * d.ty.split('.').count() - 1))
        else { return false };
        while end > 0 {
            let before = end - 1;
            let annotation = if self.t(before) == ")" {
                self.pair(before).and_then(|i| i.checked_sub(1))
            } else {
                Some(before)
            };
            match annotation.filter(|&i| self.kind(i) == Some(Tok::Annotation)) {
                Some(i) => end = i,
                None => break,
            }
        }
        end > 0 && self.t(end - 1) == ">"
    }

    pub(crate) fn has_postfix_java_array(&self, at: usize) -> bool {
        let Some(close) = self.tok_at(at).filter(|&i| self.t(i + 1) == "(")
            .and_then(|i| self.pair(i + 1)) else { return false };
        // A dimension can begin with a type-use annotation.
        self.t(close + 1) == "[" || self.kind(close + 1) == Some(Tok::Annotation)
    }

    /// The function whose body holds `at`, innermost.
    fn fun_at(&self, at: usize) -> Option<usize> {
        self.syms
            .decls
            .iter()
            .enumerate()
            .filter(|(_, d)| d.body.as_ref().is_some_and(|b| b.contains(&at)))
            .max_by_key(|(_, d)| d.offset)
            .map(|(i, _)| i)
    }

    /// `fun Recv.name`: the receiver type text of a declaration, if it is an extension.
    pub(crate) fn receiver_text(&self, d: &Decl) -> Option<String> {
        let i = self.tok_at(d.offset)?;
        if i == 0 || self.t(i - 1) != "." {
            return None;
        }
        let mut j = i - 1;
        while j > 0 && !matches!(self.t(j - 1), "fun" | "val" | "var") {
            j -= 1;
            if self.t(j) == ">" || self.t(j) == ")" {
                // `fun <T> Recv<T>.x` / `(A) -> B`: walk over the brackets
                let mut depth = 0;
                while j > 0 {
                    match self.t(j) {
                        ">" | ")" => depth += 1,
                        "<" | "(" => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                    j -= 1;
                }
            }
        }
        // skip the fun's own type parameters
        if self.t(j) == "<" {
            let mut depth = 0;
            while j < i {
                match self.t(j) {
                    "<" => depth += 1,
                    ">" => {
                        depth -= 1;
                        if depth == 0 {
                            j += 1;
                            break;
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
        }
        (j < i - 1).then(|| self.text[self.start(j)..self.end(i - 2)].to_string())
    }

    /// The type a `typealias` declared at `r` stands for, also when it goes on past a line
    /// (`typealias Body =` and `Html.() -> Unit` on the next line).
    fn alias_text(&self, r: &DeclRef) -> Option<String> {
        let k = self.tok_at(r.1)?;
        let eq = (k..self.toks.len()).find(|&e| self.t(e) == "=")?;
        let first = eq + 1;
        let mut depth = 0i32;
        let mut last = first;
        let mut j = first;
        while j < self.toks.len() {
            let joined = matches!(self.t(j - 1), "." | "," | "(" | "<" | "=" | ":" | "@")
                || j > 1 && self.arrow(j - 2)
                || matches!(self.t(j), "." | "?" | ")" | ">" | ",")
                || self.arrow(j);
            if j > first && depth == 0 && self.newline_before(j) && !joined {
                break;
            }
            match self.t(j) {
                "(" | "<" => depth += 1,
                ">" if self.arrow(j - 1) => {}
                ")" | ">" => depth -= 1,
                _ => {}
            }
            last = j;
            j += 1;
        }
        (last >= first && first < self.toks.len())
            .then(|| self.text[self.start(first)..self.end(last)].to_string())
    }

    pub(crate) fn class_has_type_params(&self, d: &Decl) -> bool {
        self.tok_at(d.offset).is_none_or(|i| self.t(i + 1) == "<")
    }

    /// Type parameters seen in the declaration, with their bounds (`""` for none): its own
    /// (`fun <T, R> …`, `class Box<T : Item>`), then those of the classes around it.
    fn type_params(&self, d: &Decl) -> Vec<(String, String)> {
        let Some(i) = self.tok_at(d.offset) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        if d.kind.is_type() {
            self.type_param_list(i + 1, &mut out);
        } else {
            let mut j = i;
            while j > 0 && !matches!(self.t(j), "fun" | "val" | "var" | "class" | "interface") {
                j -= 1;
            }
            if j < i {
                self.type_param_list(j + 1, &mut out);
            }
        }
        self.where_bounds(i, &mut out);
        for c in self.classes_at(d.offset) {
            if let Some(k) = self.tok_at(self.syms.decls[c].offset) {
                let from = out.len();
                self.type_param_list(k + 1, &mut out);
                let mut own = out.split_off(from);
                self.where_bounds(k, &mut own);
                out.append(&mut own);
            }
        }
        out
    }

    /// Bounds from the `where T : A, T : B` clause of the declaration named at token `name`, for
    /// the type parameters in `out`: the first fills an empty bound, each other is one more entry.
    fn where_bounds(&self, name: usize, out: &mut Vec<(String, String)>) {
        let mut k = name + 1;
        let mut depth = 0i32;
        while k < self.toks.len() {
            match self.t(k) {
                "(" | "[" | "<" => depth += 1,
                ")" | "]" | ">" => depth -= 1,
                "where" if depth == 0 => break,
                "{" | "=" | ";" | "}" | "fun" | "val" | "var" | "class" | "interface"
                    if depth <= 0 =>
                {
                    return;
                }
                _ => {}
            }
            k += 1;
        }
        k += 1;
        while k + 2 < self.toks.len() && self.ident(k) && self.t(k + 1) == ":" {
            let (a, mut e, mut d) = (k + 2, k + 2, 0);
            while e < self.toks.len() && !(d == 0 && matches!(self.t(e), "," | "{" | "=")) {
                match self.t(e) {
                    "<" | "(" => d += 1,
                    ">" | ")" => d -= 1,
                    _ => {}
                }
                if d < 0 {
                    break;
                }
                e += 1;
            }
            let name = self.name(k);
            if e > a && out.iter().any(|p| p.0 == name) {
                let bound = self.text[self.start(a)..self.end(e - 1)].to_string();
                match out.iter_mut().find(|p| p.0 == name && p.1.is_empty()) {
                    Some(p) => p.1 = bound,
                    None => out.push((name.to_string(), bound)),
                }
            }
            if self.t(e) != "," {
                break;
            }
            k = e + 1;
        }
    }

    /// Reads `<A, B : Bound>` at token `open` into `out`.
    fn type_param_list(&self, open: usize, out: &mut Vec<(String, String)>) {
        if self.t(open) != "<" {
            return;
        }
        let mut k = open + 1;
        let mut depth = 0;
        while k < self.toks.len() && !(depth == 0 && self.t(k) == ">") {
            match self.t(k) {
                "<" => depth += 1,
                ">" => depth -= 1,
                "(" | ")" | "{" | "}" | "=" => return,
                _ => {}
            }
            if depth == 0 && self.ident(k) && matches!(self.t(k + 1), "," | ">" | ":") {
                let name = self.name(k).to_string();
                let mut bound = String::new();
                if self.t(k + 1) == ":" {
                    // the bound runs to the `,` or `>` that closes it
                    let a = k + 2;
                    let mut e = a;
                    let mut d = 0;
                    while e < self.toks.len() && !(d == 0 && matches!(self.t(e), "," | ">")) {
                        match self.t(e) {
                            "<" => d += 1,
                            ">" => d -= 1,
                            _ => {}
                        }
                        e += 1;
                    }
                    if e > a {
                        bound = self.text[self.start(a)..self.end(e - 1)].to_string();
                    }
                    k = e;
                } else {
                    k += 1;
                }
                out.push((name, bound));
                continue;
            }
            k += 1;
        }
    }
}

/// The arguments of a call, as far as they tell overloads apart.
#[derive(Clone, Debug, Default)]
struct Args {
    count: usize,
    named: Vec<String>,
    lambda: bool,
    end: Option<usize>,
}

fn fits(d: &Decl, args: &Args) -> bool {
    if d.kind != Kind::Fun {
        return true;
    }
    let ps = &d.params;
    // a Kotlin `vararg` takes any number of arguments, none too
    let required = ps
        .iter()
        .filter(|p| !p.has_default && !is_vararg(p))
        .count();
    (args.count <= ps.len() || ps.iter().any(is_vararg))
        && args.count >= required
        && args.named.iter().all(|a| ps.iter().any(|p| p.name == *a))
}

fn is_vararg(p: &crate::kotlin::Param) -> bool {
    p.vararg
}

/// A function-typed parameter a lambda goes to ([`Resolver::fun_param_inputs`]).
struct FunParam {
    /// The file that spells the function type, where it does and its type parameters.
    file: Rc<FileInfo>,
    at: usize,
    tparams: Vec<(String, String)>,
    /// `T` of `T.(A) -> R`.
    receiver: Option<String>,
    /// `A, B` of `(A, B) -> R`; empty for none.
    params: String,
    /// Type parameters of a generic typealias and the type arguments given to it,
    subst: Vec<(String, String)>,
    /// spelled in this file, at this place, with these type parameters.
    site: Option<SpelledAt>,
}

/// Where a type is spelled: the file, the place and the type parameters seen there.
type SpelledAt = (Rc<FileInfo>, usize, Vec<(String, String)>);

/// A type without its annotations, `suspend`, outer parentheses and `?`:
/// `(@Composable Body)?` gives `Body`.
fn strip_type_decor(ty: &str) -> &str {
    let mut t = ty.trim();
    loop {
        if let Some(rest) = t.strip_prefix('@') {
            t = rest.trim_start_matches(|c: char| c.is_alphanumeric() || c == '_' || c == '.');
            t = t.trim_start();
        } else if let Some(rest) = t.strip_prefix("suspend ") {
            t = rest.trim_start();
        } else if let Some(rest) = t.strip_suffix('?') {
            t = rest.trim_end();
        } else if t.starts_with('(') && close_paren(t, 0) == Some(t.len() - 1) {
            t = t[1..t.len() - 1].trim();
        } else {
            return t;
        }
    }
}

/// The `)` that closes the `(` at byte `open` of `t`.
fn close_paren(t: &str, open: usize) -> Option<usize> {
    let mut depth = 0;
    for (i, c) in t.bytes().enumerate().skip(open) {
        match c {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

/// The receiver and the parameter list of a function type: `T.(A, B) -> R` gives `T` and
/// `A, B`. Annotations, `suspend`, outer parentheses and `?` are read through
/// (`(@Composable T.() -> Unit)?`). `None` for a type that is not a function type.
fn fun_type_parts(ty: &str) -> Option<(Option<&str>, &str)> {
    let t = strip_type_decor(ty);
    // the first `->` outside parentheses and angle brackets
    let b = t.as_bytes();
    let mut depth = 0i32;
    let mut arrow = None;
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'-' if depth == 0 && b.get(i + 1) == Some(&b'>') => {
                arrow = Some(i);
                break;
            }
            b'-' if b.get(i + 1) == Some(&b'>') => i += 1,
            b'(' | b'<' => depth += 1,
            b')' | b'>' => depth -= 1,
            _ => {}
        }
        i += 1;
    }
    let inputs = t[..arrow?].trim();
    if !inputs.ends_with(')') {
        return None;
    }
    let mut open = None;
    let mut depth = 0;
    for (i, c) in inputs.bytes().enumerate().rev() {
        match c {
            b')' => depth += 1,
            b'(' => {
                depth -= 1;
                if depth == 0 {
                    open = Some(i);
                    break;
                }
            }
            _ => {}
        }
    }
    let open = open?;
    let params = inputs[open + 1..inputs.len() - 1].trim();
    let before = inputs[..open].trim();
    let receiver = if before.is_empty() {
        None
    } else {
        Some(before.strip_suffix('.')?.trim())
    };
    Some((receiver, params))
}

/// Like Kotlin, overloads that need no `vararg` win over ones that do.
fn plain_first<T>(v: Vec<T>, vararg: impl Fn(&T) -> bool) -> Vec<T> {
    if v.iter().all(&vararg) {
        return v;
    }
    v.into_iter().filter(|x| !vararg(x)).collect()
}

/// Reads files for a resolver: open tabs first, then what was read ahead, then the disk.
#[derive(Default)]
pub struct Texts {
    pub open: HashMap<PathBuf, Arc<str>>,
    /// Files read from disk before the index's lock was taken, each taken once.
    ahead: std::sync::Mutex<HashMap<PathBuf, Option<Arc<str>>>>,
    /// The index's lock is held: the disk is not read, a file wanted is noted in `missed`
    /// instead (read ahead after the lock is let go, and the step done again).
    locked: std::sync::atomic::AtomicBool,
    missed: std::sync::Mutex<Vec<PathBuf>>,
}

#[cfg(test)]
thread_local! {
    /// Full scans of a body for a name that is not one plain word (tests bound them).
    pub static BODY_PROBES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
thread_local! {
    /// Walks of a file's tokens for the names to look for ([`FileInfo::name_ranges`]).
    pub static NAME_WALKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
thread_local! {
    /// Files [`Texts::read_fresh`] read from disk on this thread (tests count reads with it).
    pub static DISK_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl Texts {
    pub fn new(open: HashMap<PathBuf, Arc<str>>) -> Texts {
        Texts {
            open,
            ..Default::default()
        }
    }

    pub fn read(&self, p: &Path) -> Option<Arc<str>> {
        self.read_or_miss(p).ok().flatten()
    }

    /// The text of `p` as it is now: an open tab's, else the disk's (a copy read ahead, maybe
    /// before the file changed, is dropped).
    pub fn read_fresh(&self, p: &Path) -> Option<Arc<str>> {
        if let Some(t) = self.open.get(p) {
            return Some(t.clone());
        }
        self.ahead
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(p);
        #[cfg(test)]
        DISK_READS.with(|n| n.set(n.get() + 1));
        std::fs::read_to_string(p).ok().map(Arc::from)
    }

    /// [`Texts::read`]; `Err` while the lock is held and the file was not read ahead.
    fn read_or_miss(&self, p: &Path) -> Result<Option<Arc<str>>, ()> {
        if let Some(t) = self.open.get(p) {
            return Ok(Some(t.clone()));
        }
        let ahead = self
            .ahead
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(p);
        match ahead {
            Some(t) => Ok(t),
            None if self.locked.load(std::sync::atomic::Ordering::Relaxed) => {
                let mut missed = self.missed.lock().unwrap_or_else(|e| e.into_inner());
                if !missed.iter().any(|m| m == p) {
                    missed.push(p.to_path_buf());
                }
                Err(())
            }
            None => Ok(std::fs::read_to_string(p).ok().map(Arc::from)),
        }
    }

    /// Keeps `text` of `p` for its next [`Texts::read`] (a step to do again).
    fn keep(&self, p: &Path, text: Arc<str>) {
        if !self.open.contains_key(p) {
            self.ahead
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(p.to_path_buf(), Some(text));
        }
    }

    /// The index's lock is taken (`true`) or let go: [`Texts::read`] then never reads the disk.
    pub fn set_locked(&self, locked: bool) {
        self.locked
            .store(locked, std::sync::atomic::Ordering::Relaxed);
    }

    /// Whether a file was wanted under the lock and not read: what was worked out since may be
    /// wrong.
    pub fn missed(&self) -> bool {
        !self
            .missed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    }

    /// Reads the files wanted under the lock (call without it); `false` when none were.
    pub fn read_missed(&self) -> bool {
        let missed = std::mem::take(&mut *self.missed.lock().unwrap_or_else(|e| e.into_inner()));
        self.read_ahead(missed.iter().map(PathBuf::as_path));
        !missed.is_empty()
    }

    /// Reads `paths` from disk now (without the index's lock), for the next [`Texts::read`]
    /// of each.
    pub fn read_ahead<'p>(&self, paths: impl IntoIterator<Item = &'p Path>) {
        for p in paths {
            let known = self.open.contains_key(p)
                || self
                    .ahead
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .contains_key(p);
            if !known {
                let t = std::fs::read_to_string(p).ok().map(Arc::from);
                self.ahead
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(p.to_path_buf(), t);
            }
        }
    }
}

/// A lambda's receiver, whether it is a library DSL's not known here, and whether an unknown
/// lambda was met on the way ([`Cache::met_unknown`]).
type LambdaReceiver = (Option<Ty>, bool, bool);

/// What a resolver learned (files read, types found): kept across short index locks, so the
/// worker can let the editor update the index between chunks of a long job.
#[derive(Default)]
pub struct Cache {
    files: RefCell<HashMap<PathBuf, Option<Rc<FileInfo>>>>,
    /// Every file read, also after [`Resolver::forget`]: what the answers depend on.
    read: RefCell<HashSet<PathBuf>>,
    types: RefCell<HashMap<(PathBuf, usize), Option<Ty>>>,
    /// Each lambda's receiver from the call it goes to, by its `{` ([`Resolver::dsl_receiver`]):
    /// every name in it asks again.
    lambdas: RefCell<HashMap<(PathBuf, usize), LambdaReceiver>>,
    packages: RefCell<Option<HashSet<String>>>,
    depth: RefCell<usize>,
    /// Set when the depth guard cut a resolution short: its `None` is not an answer to keep.
    cut: std::cell::Cell<bool>,
    /// The token being resolved is in a Java file ([`Resolver::resolve_tok`]).
    java_site: std::cell::Cell<bool>,
    /// Where that Java token is (its file and byte), for what only a subclass may call.
    use_site: RefCell<Option<(PathBuf, usize)>>,
    /// Accessor names are not looked up ([`Resolver::accessor_members`]): the second try after
    /// what they reached was no use.
    no_accessors: std::cell::Cell<bool>,
    /// The name a `::` reference is being resolved for: a method of that name wins over a
    /// getter of that property name ([`Resolver::member_of`]).
    reference: RefCell<Option<String>>,
    /// Find usages asks about a name again as if a lambda whose receiver is not known (a library's
    /// `head { }`, `x.apply { }` on an unknown `x`) had none ([`Resolver::use_in_any_lambda`]).
    any_lambda: std::cell::Cell<bool>,
    /// The `lambdas` of those second answers, never mixed with the sure ones.
    any_lambdas: RefCell<HashMap<(PathBuf, usize), LambdaReceiver>>,
    /// The name asked for met such a lambda: only then can a second answer differ.
    met_unknown: std::cell::Cell<bool>,
    /// How many names were resolved (tests count the work).
    #[cfg(test)]
    resolved: std::cell::Cell<usize>,
}

impl Cache {
    /// Every file this cache's resolvers read.
    pub fn files_read(&self) -> HashSet<PathBuf> {
        self.read.borrow().clone()
    }

    /// Drops the types worked out (some may have missed a file that was not read yet).
    pub fn forget_types(&self) {
        self.types.borrow_mut().clear();
        self.lambdas.borrow_mut().clear();
        self.any_lambdas.borrow_mut().clear();
    }
}

enum CacheRef<'a> {
    #[cfg(test)]
    Own(Box<Cache>),
    Shared(&'a Cache),
}

impl std::ops::Deref for CacheRef<'_> {
    type Target = Cache;
    fn deref(&self) -> &Cache {
        match self {
            #[cfg(test)]
            CacheRef::Own(c) => c,
            CacheRef::Shared(c) => c,
        }
    }
}

/// Answers "what does this name mean" for one job (one opened file, one search).
pub struct Resolver<'a> {
    pub index: &'a Index,
    texts: &'a Texts,
    c: CacheRef<'a>,
}

impl<'a> Resolver<'a> {
    #[cfg(test)]
    pub fn new(index: &'a Index, texts: &'a Texts) -> Resolver<'a> {
        Resolver {
            index,
            texts,
            c: CacheRef::Own(Box::default()),
        }
    }

    /// A resolver that keeps what it learns in `cache`.
    pub fn with(index: &'a Index, texts: &'a Texts, cache: &'a Cache) -> Resolver<'a> {
        Resolver {
            index,
            texts,
            c: CacheRef::Shared(cache),
        }
    }

    /// Drops what was read for other files (memory of a long search), keeping `keep`.
    pub fn forget(&self, keep: usize) {
        let mut f = self.c.files.borrow_mut();
        if f.len() > keep {
            f.clear();
        }
    }

    pub fn file(&self, p: &Path) -> Option<Rc<FileInfo>> {
        if let Some(f) = self.c.files.borrow().get(p) {
            return f.clone();
        }
        // not read yet (the index's lock is held): not known as missing either
        let f = self
            .texts
            .read_or_miss(p)
            .ok()?
            .map(|t| Rc::new(FileInfo::new(p, t)));
        self.c.files.borrow_mut().insert(p.to_path_buf(), f.clone());
        self.c.read.borrow_mut().insert(p.to_path_buf());
        f
    }

    /// The file read from `text` (already read by the caller), unless it is known already with
    /// that same text: the offsets found go with `text`.
    fn file_from(&self, p: &Path, text: &Arc<str>) -> Rc<FileInfo> {
        let known = self.c.files.borrow().get(p).cloned().flatten();
        if let Some(f) = known {
            if Arc::ptr_eq(&f.text, text) || f.text == *text {
                return f;
            }
            self.changed(p);
        }
        let f = Rc::new(FileInfo::new(p, text.clone()));
        self.c
            .files
            .borrow_mut()
            .insert(p.to_path_buf(), Some(f.clone()));
        self.c.read.borrow_mut().insert(p.to_path_buf());
        f
    }

    fn decl(&self, r: &DeclRef) -> Option<(Rc<FileInfo>, usize)> {
        let f = self.file(&r.0)?;
        let i = f.syms.decls.iter().position(|d| d.offset == r.1)?;
        Some((f, i))
    }

    fn guard(&self) -> Option<DepthGuard<'_>> {
        let mut d = self.c.depth.borrow_mut();
        if *d > 24 {
            self.c.cut.set(true);
            return None;
        }
        *d += 1;
        Some(DepthGuard(&self.c.depth))
    }

    // ---------------------------------------------------------------- types by name

    fn is_package(&self, p: &str) -> bool {
        let mut cache = self.c.packages.borrow_mut();
        let set = cache.get_or_insert_with(|| {
            let mut s = HashSet::new();
            for f in self.index.files.values() {
                let mut p = f.package.as_str();
                s.insert(p.to_string());
                while let Some((a, _)) = p.rsplit_once('.') {
                    s.insert(a.to_string());
                    p = a;
                }
            }
            s
        });
        set.contains(p)
    }

    /// Declarations whose qualified name is `fqn` (`pkg.Outer.Inner`, `pkg.Outer.Companion.X`).
    fn by_fqn(&self, fqn: &str) -> Vec<DeclRef> {
        let (head, name) = fqn.rsplit_once('.').unwrap_or(("", fqn));
        let mut out = Vec::new();
        for (p, f, d) in self.index.named(name) {
            if self.qualified_parent(f, d) == head {
                out.push((p.clone(), d.offset));
            }
        }
        out
    }

    /// `pkg.Outer` of a member of `Outer` (its container chain), `pkg` of a top-level one.
    fn qualified_parent(&self, f: &FileSyms, d: &Decl) -> String {
        let mut chain = Vec::new();
        let mut c = d.container.clone();
        let mut before = d.offset;
        while let Some(name) = c {
            chain.push(name.to_string());
            let outer = f
                .decls
                .iter()
                .filter(|x| x.kind.is_type() && *x.name == *name && x.offset < before)
                .max_by_key(|x| x.offset);
            match outer {
                Some(o) => {
                    before = o.offset;
                    c = o.container.clone();
                }
                None => break,
            }
            if chain.len() > 8 {
                break;
            }
        }
        let mut parts: Vec<&str> = Vec::new();
        if !f.package.is_empty() {
            parts.push(&f.package);
        }
        parts.extend(chain.iter().rev().map(String::as_str));
        parts.join(".")
    }

    /// Types named `name` that the code at `at` of `f` sees, best first.
    fn visible_types(&self, f: &FileInfo, name: &str, at: usize) -> Vec<DeclRef> {
        // nested in the enclosing classes or their supertypes
        for c in f.classes_at(at) {
            let r = (f.path.clone(), f.syms.decls[c].offset);
            for t in self.hierarchy_up(&Ty::Decl(r)) {
                if let Ty::Decl(t) = t {
                    let found: Vec<DeclRef> = self
                        .members(&t)
                        .into_iter()
                        .filter(|(m, d)| d.kind.is_type() && d.name == name && m.0 == t.0)
                        .map(|(m, _)| m)
                        .collect();
                    if !found.is_empty() {
                        return found;
                    }
                }
            }
        }
        self.top_level(f, name, true)
    }

    /// Top-level declarations named `name` visible in `f`: imports, the file, its package, `*`.
    fn top_level(&self, f: &FileInfo, name: &str, types: bool) -> Vec<DeclRef> {
        let want = |d: &Decl| d.kind.is_type() == types || !types && d.kind == Kind::Fun;
        if let Some(fqns) = f.imports.named.get(name) {
            // an explicit import wins over the package and `*` (a library class too, which
            // the project does not declare)
            let mut v: Vec<DeclRef> = fqns
                .iter()
                .flat_map(|q| self.by_fqn(q))
                .filter(|r| {
                    self.decl(r).is_some_and(|(g, i)| {
                        (want(&g.syms.decls[i]) || types) && visible(f, &r.0, &g.syms.decls[i])
                    })
                })
                .collect();
            same_source_set_first(f, &mut v);
            return v;
        }
        let mut here = Vec::new();
        let mut star = Vec::new();
        for (p, g, d) in self.index.named(name) {
            if !want(d) || !visible(f, p, d) {
                continue;
            }
            if d.container.is_some() {
                // a member of an object or enum under `import a.Color.*` (Java: `import static`)
                if !f.imports.stars.is_empty()
                    && f.imports.stars.contains(&self.qualified_parent(g, d))
                {
                    star.push((p.clone(), d.offset));
                }
            } else if g.package == f.syms.package || *p == f.path {
                here.push((p.clone(), d.offset));
            } else if f.imports.stars.contains(&g.package) {
                star.push((p.clone(), d.offset));
            }
        }
        // the open file's own text may differ from the index
        if f.syms
            .decls
            .iter()
            .any(|d| d.name == name && d.container.is_none() && want(d))
        {
            here.retain(|r| r.0 != f.path);
            here.extend(
                f.syms
                    .decls
                    .iter()
                    .filter(|d| d.name == name && d.container.is_none() && want(d))
                    .map(|d| (f.path.clone(), d.offset)),
            );
        }
        let mut v = if !here.is_empty() { here } else { star };
        same_source_set_first(f, &mut v);
        v
    }

    /// A type written as text in file `f` at `at`: `List<User>?`, `Outer.Inner`, `pkg.Type`.
    fn type_text(
        &self,
        f: &FileInfo,
        text: &str,
        at: usize,
        tparams: &[(String, String)],
    ) -> Option<Ty> {
        let _g = self.guard()?;
        let t = text.trim().trim_end_matches('?').trim();
        let t = t.strip_prefix("vararg ").unwrap_or(t).trim();
        if t.is_empty() {
            return None;
        }
        if t.starts_with('(') || t.contains("->") {
            return Some(Ty::Lib("Function".into(), Vec::new()));
        }
        let (base, args) = match t.find('<') {
            Some(i) if t.ends_with('>') => (&t[..i], split_top(&t[i + 1..t.len() - 1])),
            _ => (t, Vec::new()),
        };
        let base = base.trim().trim_end_matches("[]");
        let args: Vec<Ty> = args
            .iter()
            .map(|a| {
                let a = a
                    .trim()
                    .trim_start_matches("out ")
                    .trim_start_matches("in ");
                if a == "*" {
                    Ty::Any
                } else {
                    self.type_text(f, a, at, tparams).unwrap_or(Ty::Any)
                }
            })
            .collect();
        // a type parameter: what its bounds are, when they are project types
        if tparams.iter().any(|(p, _)| p == base) {
            let mut bounds: Vec<Ty> = tparams
                .iter()
                .filter(|(p, _)| p == base)
                .filter_map(|(_, b)| match self.type_text(f, b, at, &[]) {
                    Some(t @ Ty::Decl(_)) => Some(t),
                    _ => None,
                })
                .collect();
            return Some(match bounds.len() {
                0 => Ty::Any,
                1 => bounds.remove(0),
                _ => Ty::All(bounds),
            });
        }
        let segs: Vec<&str> = base.split('.').map(str::trim).collect();
        // `pkg.a.Type`
        let mut start = 0;
        let mut found: Vec<DeclRef> = Vec::new();
        for k in (1..segs.len()).rev() {
            let pkg = segs[..k].join(".");
            if self.is_package(&pkg) {
                found = self.by_fqn(&segs[..=k].join("."));
                start = k;
                break;
            }
        }
        if found.is_empty() {
            start = 0;
            found = self.visible_types(f, segs[0], at);
        }
        let mut cur = found.into_iter().next();
        for s in &segs[start + 1..] {
            let Some(c) = cur.clone() else { break };
            cur = self
                .members(&c)
                .into_iter()
                .find(|(_, d)| d.kind.is_type() && d.name == *s)
                .map(|(r, _)| r);
        }
        match cur {
            Some(r) => {
                // a typealias is its aliased type
                if let Some((g, i)) = self.decl(&r)
                    && g.syms.decls[i].kind == Kind::TypeAlias
                {
                    let ti = g.tok_at(r.1)?;
                    let e = g.expr_end(ti + 2, g.toks.len());
                    let aliased = g.text[g.start(ti + 2)..g.end(e.saturating_sub(1))].to_string();
                    return self.type_text(&g, &aliased, r.1, &[]);
                }
                Some(Ty::Decl(r))
            }
            None => Some(Ty::Lib(segs.last()?.to_string(), args)),
        }
    }

    // ---------------------------------------------------------------- members and hierarchy

    /// Declarations directly inside a class (constructor properties included).
    fn members(&self, class: &DeclRef) -> Vec<(DeclRef, Decl)> {
        let Some((f, ci)) = self.decl(class) else {
            return Vec::new();
        };
        let c = &f.syms.decls[ci];
        let end = f.bodies.get(&ci).map_or(c.offset, |b| b.end);
        f.syms
            .decls
            .iter()
            .filter(|d| {
                d.container.as_deref() == Some(c.name.as_str())
                    && d.offset >= c.offset
                    && d.offset <= end
            })
            .map(|d| ((f.path.clone(), d.offset), d.clone()))
            .collect()
    }

    fn supertypes(&self, class: &DeclRef) -> Vec<Ty> {
        let Some((f, ci)) = self.decl(class) else {
            return Vec::new();
        };
        let d = &f.syms.decls[ci];
        let mut out = Vec::new();
        for s in &d.supers {
            // resolved where the class is declared, outside its own body
            if let Some(t) = self.type_text(&f, s, d.offset, &[]) {
                out.push(t);
            }
        }
        out
    }

    /// The type and every type above it, nearest first.
    fn hierarchy_up(&self, t: &Ty) -> Vec<Ty> {
        let mut out = match t {
            Ty::All(v) => v.clone(),
            _ => vec![t.clone()],
        };
        let mut i = 0;
        while i < out.len() && out.len() < 64 {
            if let Ty::Decl(r) = out[i].clone() {
                for s in self.supertypes(&r) {
                    if !out.contains(&s) {
                        out.push(s);
                    }
                }
            }
            i += 1;
        }
        out
    }

    fn companion(&self, class: &DeclRef) -> Option<DeclRef> {
        self.members(class)
            .into_iter()
            .find(|(_, d)| d.kind == Kind::Object && d.has_modifier("companion"))
            .map(|(r, _)| r)
    }

    fn is_object(&self, r: &DeclRef) -> bool {
        self.decl(r)
            .is_some_and(|(f, i)| f.syms.decls[i].kind == Kind::Object)
    }

    fn is_java(r: &DeclRef) -> bool {
        r.0.extension().is_some_and(|e| e == "java")
    }

    /// Members named `name` of a value of type `t`: its class and the classes above it, the
    /// nearest that has one.
    fn member_of(&self, t: &Ty, name: &str, args: Option<&Args>) -> Vec<DeclRef> {
        let reference = self.c.reference.borrow().as_deref() == Some(name);
        // the accessors found so far: the nearest class's getter and its setter may sit in
        // different classes (`Child.setName` over `Base.getName`)
        let mut accessors: Vec<(bool, DeclRef)> = Vec::new();
        // a Java call with arguments weighs a Kotlin class's real methods and the accessors it
        // generates together, by their parameter lists ([`Resolver::by_arg_types`]): the nearest
        // real methods are kept beside them
        let java_call = args.is_some() && self.c.java_site.get();
        let mut real: Option<Vec<DeclRef>> = None;
        for c in self.hierarchy_up(t) {
            let Ty::Decl(c) = c else { continue };
            let members = self.members(&c);
            let found: Vec<(DeclRef, Decl)> = members
                .iter()
                // a Java `static` belongs to the class, not to its values
                .filter(|(_, d)| {
                    d.name == name
                        && !d.kind.is_type()
                        && !(Self::is_java(&c) && d.has_modifier("static"))
                        // a Java field Kotlin cannot see here (private, or package-private
                        // from another package) is none of Kotlin's: it hides no accessor
                        && !(Self::is_java(&c)
                            && d.kind != Kind::Fun
                            && !self.c.java_site.get()
                            && !self.java_member_reaches(&c, d, Some(t)))
                })
                .cloned()
                .collect();
            // Kotlin's `x.isOn` is the property, also when a Java method has that name; a Java
            // field of that name wins over a getter, and so does a method a `::` refers to
            let no_field = found.iter().all(|(_, d)| d.kind == Kind::Fun);
            let defer = java_call && !Self::is_java(&c) && !found.is_empty() && no_field;
            if found.is_empty() || args.is_none() && no_field && !reference || defer {
                let v = self.accessor_members(&c, &members, name, args, t);
                if !v.is_empty() {
                    accessors.extend(v);
                    if defer && real.is_none() {
                        real = pick(found, args);
                    }
                    continue;
                }
            }
            if defer {
                // methods here; accessors may still come from a class above
                if real.is_none() {
                    real = pick(found, args);
                }
                continue;
            }
            // a method of that name above the class with accessors does not replace them, but a
            // real field does: a member beats a synthetic property, wherever in the hierarchy
            if (accessors.is_empty() || args.is_none() && !no_field)
                && let Some(v) = pick(found.clone(), args)
            {
                if real.is_none() || args.is_none() {
                    return v;
                }
            } else if java_call && real.is_none() && !accessors.is_empty() {
                real = pick(found, args);
            }
        }
        let mut out = self.pair_accessors(accessors);
        if out.is_empty() {
            return real.unwrap_or_default();
        }
        for r in real.unwrap_or_default() {
            if !out.contains(&r) {
                out.push(r);
            }
        }
        out
    }

    /// kotlinc's choice among the Java accessors found for one property (its
    /// `JavaSyntheticPropertiesScope`), for both directions of the search: the getter nearest the
    /// receiver, then the setter named exactly as that getter says (`getURL` gives `setURL`, so
    /// a child's `setUrl` is another method; `isEnabled` gives `setEnabled`), the nearest of
    /// that name. Getters come first.
    fn pair_accessors(&self, found: Vec<(bool, DeclRef)>) -> Vec<DeclRef> {
        let name_of = |r: &DeclRef| self.decl(r).map(|(f, i)| f.syms.decls[i].name.clone());
        let getter = found.iter().find(|(set, _)| !set).map(|(_, r)| r.clone());
        // Kotlin properties (a Java caller's view): each is its own declaration, with its own
        // accessors, and which one a call means is told by its arguments ([`Resolver::by_arg_types`])
        if getter.as_ref().is_some_and(|g| self.decl(g).is_some_and(|(f, _)| !f.java)) {
            let mut out: Vec<DeclRef> = Vec::new();
            for (_, r) in found {
                if !out.contains(&r) {
                    out.push(r);
                }
            }
            return out;
        }
        // (a Kotlin property's accessors are the one declaration: no name to match)
        let want = getter
            .as_ref()
            .filter(|r| self.decl(r).is_some_and(|(f, _)| f.java))
            .and_then(name_of)
            .map(|g| {
                let tail = g.strip_prefix("is").or(g.strip_prefix("get")).unwrap_or(&g);
                format!("set{tail}")
            });
        // the setters of that name that kotlinc takes for this getter: when there are several
        // (overloads), none is the property's setter
        let mut setters: Vec<DeclRef> = Vec::new();
        // (an override and the method it overrides are one: the nearest is the member)
        let mut seen: Vec<(String, String)> = Vec::new();
        for (_, r) in found.iter().filter(|(set, _)| *set) {
            let key = self.decl(r).map(|(f, i)| {
                let d = &f.syms.decls[i];
                (d.name.clone(), d.params.first().map(|p| plain_type(&p.ty)).unwrap_or_default())
            });
            if let Some(k) = key {
                if seen.contains(&k) {
                    continue;
                }
                seen.push(k);
            }
            let named = want.is_none() || name_of(r) == want;
            let fits = match (&getter, want.is_some()) {
                (Some(g), true) => self.setter_eligible(g, r),
                _ => true,
            };
            if named && fits && !setters.contains(r) {
                setters.push(r.clone());
            }
        }
        let java = want.is_some();
        let mut out: Vec<DeclRef> = getter.into_iter().collect();
        if java && setters.len() > 1 {
            return out;
        }
        out.extend(setters.into_iter().next());
        out
    }

    /// The members of class `c` that `name` reaches through the other language's spelling:
    /// on a Java class, the getter and setter of the Kotlin property `name` (not called: `x.foo`);
    /// on a Kotlin class, the property whose Java getter (no argument) or setter (one) is `name`.
    /// Each with whether it is a setter, getters first. Which of them a use means is decided by
    /// [`Resolver::by_accessor_use`].
    fn accessor_members(
        &self,
        c: &DeclRef,
        members: &[(DeclRef, Decl)],
        name: &str,
        args: Option<&Args>,
        recv: &Ty,
    ) -> Vec<(bool, DeclRef)> {
        let mut out: Vec<(bool, DeclRef)> = Vec::new();
        let mut hidden_get = false;
        if self.c.no_accessors.get() {
            return Vec::new();
        }
        match args {
            None if Self::is_java(c) => {
                for (r, m) in members {
                    // the name first: most members are no accessor of `name`
                    let Some((role, prop)) = java_role(&m.name) else {
                        continue;
                    };
                    let is_set = role == Role::Set && is_form(name) && m.name[3..] == name[2..];
                    if prop != name && !is_set {
                        continue;
                    }
                    let Some((f, i)) = self.decl(r) else { continue };
                    if self.java_property_for(&f, i, Some(name)).is_some_and(|(p, _)| p == name) {
                        // an accessor the use cannot call makes no property there: an
                        // extension of that name may still apply
                        if !self.java_member_reaches(c, m, Some(recv)) {
                            hidden_get |= role != Role::Set;
                            continue;
                        }
                        out.push((role == Role::Set, r.clone()));
                    }
                }
                // a setter alone is no property: Kotlin needs the getter
                if hidden_get && out.iter().all(|(set, _)| *set) {
                    return Vec::new();
                }
            }
            // Java sees a Kotlin property's accessors; Kotlin does not
            Some(a)
                if !Self::is_java(c)
                    && self.c.java_site.get()
                    && a.named.is_empty()
                    && !a.lambda
                    && a.count <= 2 =>
            {
                // most calls are no Java accessor name: only `getX` / `setX` / `isX`, or a
                // file that renames accessors with `JvmName`
                if java_role(name).is_none() && !self.file(&c.0).is_some_and(|f| f.jvm_names) {
                    return Vec::new();
                }
                for (r, m) in members {
                    if m.kind != Kind::Property {
                        continue;
                    }
                    let Some((f, i)) = self.decl(r) else { continue };
                    // a member extension property takes its receiver as a Java parameter first
                    let receiver = usize::from(f.receiver_text(&f.syms.decls[i]).is_some());
                    for (n, role) in self.kotlin_accessors(&f, i) {
                        if n == name && a.count == usize::from(role == Role::Set) + receiver {
                            // a `protected set`: for a subclass, or the same package, only
                            if role == Role::Set
                                && f.setter_narrowed(m.offset) == Some("protected")
                                && !self.protected_reaches(c, recv)
                            {
                                continue;
                            }
                            out.push((role == Role::Set, r.clone()));
                        }
                    }
                }
            }
            _ => {}
        }
        out.sort_by_key(|(set, _)| *set);
        out
    }

    /// Whether the use being resolved, on a value of type `recv` (unknown: `None`), may call the
    /// Java member `d` of class `c`: a public one or an interface's, a package-private one from
    /// the package of `c` only, a protected one as [`Resolver::protected_reaches`] says.
    fn java_member_reaches(&self, c: &DeclRef, d: &Decl, recv: Option<&Ty>) -> bool {
        let Some((cf, ci)) = self.decl(c) else { return true };
        if d.has_modifier("public") || cf.syms.decls[ci].kind == Kind::Interface {
            return true;
        }
        if d.has_modifier("private") {
            return false;
        }
        let site = self.c.use_site.borrow().clone();
        let Some(site) = site.and_then(|(p, _)| self.file(&p)) else {
            return true;
        };
        if site.syms.package == cf.syms.package {
            return true;
        }
        d.has_modifier("protected") && recv.is_none_or(|t| self.protected_reaches(c, t))
    }

    /// Whether the Java use being resolved, on a value of type `recv`, may call a protected
    /// member of class `c`: it is in the package of `c`, or in a subclass of `c` and `recv` is
    /// that subclass (`this`, or a value of the subclass's type), as Java requires.
    fn protected_reaches(&self, c: &DeclRef, recv: &Ty) -> bool {
        let Some((path, at)) = self.c.use_site.borrow().clone() else {
            return false;
        };
        let (Some(site), Some((cf, _))) = (self.file(&path), self.decl(c)) else {
            return false;
        };
        if site.syms.package == cf.syms.package {
            return true;
        }
        let recv_up = self.hierarchy_up(recv);
        site.classes_at(at).into_iter().any(|k| {
            let u = Ty::Decl((site.path.clone(), site.syms.decls[k].offset));
            self.hierarchy_up(&u).contains(&Ty::Decl(c.clone())) && recv_up.contains(&u)
        })
    }

    /// On a receiver of unknown type (`every { prefs.foo }` in a mocking lambda): the Java getter
    /// and setter of the property `name`, like the one member of a name whose class the file names
    /// ([`Resolver::qualified`]): all of one class, and that class's name is in the file.
    fn accessors_named_in(&self, f: &FileInfo, name: &str) -> Vec<DeclRef> {
        let spellings = crate::accessors::java_names_of(name);
        let mut found: Vec<(bool, DeclRef, DeclRef)> = Vec::new();
        for n in &spellings {
            for (p, _, d) in self.index.named(n) {
                // the class named in this file, before the owner's file is read
                let Some(class) = d.container.as_deref().filter(|c| f.spells(c)) else {
                    continue;
                };
                let r = (p.clone(), d.offset);
                let Some((g, gi)) = self.decl(&r) else {
                    continue;
                };
                // the class itself, not its simple name: `a.Prefs` and `b.Prefs` are two
                if f.spells(class)
                    && let Some((prop, role)) = self.java_property(&g, gi)
                    && prop == name
                    && let Some(c) = self.class_of(&g, &g.syms.decls[gi])
                    && self.java_member_reaches(&c, &g.syms.decls[gi], None)
                {
                    found.push((role == Role::Set, r, c));
                }
            }
        }
        if found.windows(2).any(|w| w[0].2 != w[1].2) {
            return Vec::new();
        }
        found.sort_by_key(|(set, r, _)| (*set, r.clone()));
        found.dedup_by(|a, b| a.1 == b.1);
        found.into_iter().map(|(_, r, _)| r).collect()
    }

    /// The class a member declaration of `f` sits in.
    fn class_of(&self, f: &FileInfo, d: &Decl) -> Option<DeclRef> {
        let c = f.classes_at(d.offset).first().copied().or_else(|| {
            f.syms
                .decls
                .iter()
                .position(|x| x.kind.is_type() && Some(x.name.as_str()) == d.container.as_deref())
        })?;
        Some((f.path.clone(), f.syms.decls[c].offset))
    }

    /// The Kotlin property a Java method of `f` is, and its role: `getFoo()` (no parameter, not
    /// `void`) and `isFoo()` (a boolean) are read as `foo` / `isFoo`; `setFoo(x)` writes it only
    /// when the class or a class above it has that getter of the same type (Kotlin needs the
    /// getter). Static and private methods are none.
    fn java_property(&self, f: &FileInfo, di: usize) -> Option<(String, Role)> {
        self.java_property_for(f, di, None)
    }

    /// [`Resolver::java_property`] for the property spelled `only`, when given: a setter serves
    /// every property its getters give (`setEnabled` is `enabled` beside `getEnabled` and
    /// `isEnabled` beside `isEnabled()`), and the spelling at the use picks.
    fn java_property_for(
        &self,
        f: &FileInfo,
        di: usize,
        only: Option<&str>,
    ) -> Option<(String, Role)> {
        let d = &f.syms.decls[di];
        if !f.java {
            return None;
        }
        let (role, prop) = java_shape(d)?;
        if role != Role::Set {
            return Some((prop, role));
        }
        let class = self.class_of(f, d)?;
        let ty = &d.params[0].ty;
        for want in [prop, format!("is{}", &d.name[3..])] {
            if only.is_some_and(|o| o != want) {
                continue;
            }
            let has_getter = self
                .hierarchy_up(&Ty::Decl(class.clone()))
                .into_iter()
                .any(|t| {
                    let Ty::Decl(c) = t else { return false };
                    Self::is_java(&c)
                        && self.members(&c).iter().any(|(mr, m)| {
                            java_shape(m).is_some_and(|(r, p)| r != Role::Set && p == want)
                                // the getter's type is read in the file that declares it
                                && self.decl(mr).is_some_and(|(gf, _)| {
                                    self.setter_takes((f, d.offset), (&gf, m.offset), &m.ty, ty)
                                })
                        })
                });
            if has_getter {
                return Some((want, Role::Set));
            }
        }
        None
    }

    /// Whether a Java setter of parameter type `setter` fits a getter of type `getter` (the
    /// types as written in `f` near byte `at`), like kotlinc: the same type, a primitive and its
    /// box, or a supertype of the getter's type (`Object`, a project superclass); a type whose
    /// supertypes are not all known here is taken to fit.
    fn setter_takes(
        &self,
        use_at: (&FileInfo, usize),
        getter_at: (&FileInfo, usize),
        getter: &str,
        setter: &str,
    ) -> bool {
        self.setter_fit(use_at, getter_at, getter, setter) != Fit::No
    }

    /// How a setter parameter type fits a getter's (the types as written near the byte given):
    /// the same type (a primitive and its box are one), a broader one, or none.
    fn setter_fit(
        &self,
        (f, at): (&FileInfo, usize),
        (gf, gat): (&FileInfo, usize),
        getter: &str,
        setter: &str,
    ) -> Fit {
        let (g, s) = (plain_type(getter), plain_type(setter));
        if g == s {
            // the same simple name: not the same type when they are two classes, or the
            // same generic class with other type arguments (`List<String>`, `List<Integer>`)
            if let (Some(Ty::Decl(a)), Some(Ty::Decl(b))) = (
                self.type_text(gf, getter, gat, &[]),
                self.type_text(f, setter, at, &[]),
            ) && a != b
            {
                return Fit::No;
            }
            return if same_type_args(getter, setter) { Fit::Same } else { Fit::No };
        }
        if s == "Object" {
            return Fit::Broader;
        }
        let boxed = |t: &str| -> Option<&'static str> {
            Some(match t {
                "int" | "Integer" => "Integer",
                "long" | "Long" => "Long",
                "boolean" | "Boolean" => "Boolean",
                "double" | "Double" => "Double",
                "float" | "Float" => "Float",
                "short" | "Short" => "Short",
                "byte" | "Byte" => "Byte",
                "char" | "Character" => "Character",
                _ => return None,
            })
        };
        let broader = |yes: bool| if yes { Fit::Broader } else { Fit::No };
        match (boxed(&g), boxed(&s)) {
            (Some(a), Some(b)) => return if a == b { Fit::Same } else { Fit::No },
            (Some(a), None) => {
                return broader(
                    matches!(s.as_str(), "Serializable" | "Comparable")
                        || s == "Number" && !matches!(a, "Boolean" | "Character"),
                );
            }
            (None, Some(_)) => return Fit::No,
            (None, None) => {}
        }
        if g == "String" {
            return broader(matches!(s.as_str(), "CharSequence" | "Comparable" | "Serializable"));
        }
        let (Some(Ty::Decl(gt)), Some(st)) = (
            self.type_text(gf, getter, gat, &[]),
            self.type_text(f, setter, at, &[]),
        ) else {
            return Fit::Broader; // not known here
        };
        let up = self.hierarchy_up(&Ty::Decl(gt));
        // a library type above the getter's: what is above it is not known
        broader(up.contains(&st) || up.iter().any(|t| matches!(t, Ty::Lib(..))))
    }

    /// Whether the Java `setter` is one kotlinc takes for `getter` (its `isGoodSetMethod`): its
    /// parameter is the getter's type, or a broader one only when it overrides a method of a
    /// class above it.
    fn setter_eligible(&self, getter: &DeclRef, setter: &DeclRef) -> bool {
        let (Some((gf, gi)), Some((sf, si))) = (self.decl(getter), self.decl(setter)) else {
            return true;
        };
        let (gd, sd) = (&gf.syms.decls[gi], &sf.syms.decls[si]);
        let Some(p) = sd.params.first() else {
            return false;
        };
        match self.setter_fit((&sf, sd.offset), (&gf, gd.offset), &gd.ty, &p.ty) {
            Fit::Same => true,
            Fit::No => false,
            Fit::Broader => self.setter_overrides(&sf, si),
        }
    }

    /// Whether the Java method at `di` of `f` overrides a method of the same name and parameter
    /// type in a class above its own.
    fn setter_overrides(&self, f: &FileInfo, di: usize) -> bool {
        let d = &f.syms.decls[di];
        let Some(class) = self.class_of(f, d) else {
            return false;
        };
        let Some(p) = d.params.first() else {
            return false;
        };
        self.hierarchy_up(&Ty::Decl(class)).into_iter().skip(1).any(|t| {
            let Ty::Decl(c) = t else { return false };
            self.members(&c).iter().any(|(_, m)| {
                m.name == d.name
                    && m.params.len() == 1
                    && plain_type(&m.params[0].ty) == plain_type(&p.ty)
            })
        })
    }

    /// The Java names of a Kotlin member property of `f`: its getter (`getFoo`, `isFoo`, or its
    /// `@get:JvmName`) and, for a `var`, its setter. None for a private, `@JvmField` or `const`
    /// one (Java sees no accessors: a `@JvmField` or `const` is read as the field itself).
    fn kotlin_accessors(&self, f: &FileInfo, di: usize) -> Vec<(String, Role)> {
        let d = &f.syms.decls[di];
        if f.java || d.kind != Kind::Property || d.container.is_none() {
            return Vec::new();
        }
        let lead = f.lead(d.offset);
        if lead.private
            || lead.field
            || d.has_modifier("private")
            || d.has_modifier("const")
            || d.has_annotation("JvmField")
        {
            return Vec::new();
        }
        let (get, set) = default_accessors(&d.name);
        let role = if is_form(&d.name) {
            Role::Is
        } else {
            Role::Get
        };
        let mut v = vec![(lead.get.unwrap_or(get), role)];
        // `var x = 0; private set` has no setter Java can call; a `protected set` has one for
        // subclasses (checked at the use, [`Resolver::accessor_members`])
        if d.mutable && f.setter_narrowed(d.offset) != Some("private") {
            v.push((lead.set.unwrap_or(set), Role::Set));
        }
        v
    }

    /// Keeps of `v` (what the name token `i` of `f` resolved to) the declarations it means:
    /// reached through the other language's spelling ([`Resolver::accessor_members`]), a Java
    /// getter in Kotlin only for a read and a setter only for a write (`x.foo += 1` both); a
    /// spelling of the declaring language itself (Java `x.foo` for `getFoo`, Kotlin `getFoo()`
    /// for a Kotlin `foo`) is none.
    fn by_accessor_use(&self, f: &FileInfo, i: usize, v: Vec<DeclRef>) -> Vec<DeclRef> {
        let name = f.name(i);
        let aliased = |r: &DeclRef| {
            self.decl(r).and_then(|(g, gi)| {
                let d = &g.syms.decls[gi];
                // an explicit import (`import a.Settings.size as getSize`) is the declaration
                // it names, whatever the alias is spelled like
                if f.imported_as(i, &d.name) {
                    return None;
                }
                // a Java accessor only through its own name or the property's spelling: an import
                // alias (`import a.Flags.setFlag as update`) names the method itself
                let java_accessor = g.java
                    && d.kind == Kind::Fun
                    && java_role(&d.name).is_some_and(|(role, prop)| {
                        if d.name == name {
                            f.property_spelling(i, &d.name)
                        } else {
                            (prop == name
                                || role == Role::Set && is_form(name) && d.name[3..] == name[2..])
                                && !f.imported_as(i, &d.name)
                        }
                    });
                // a Kotlin property only through one of its Java accessor names (an import alias
                // `import a.foo as bar` is no accessor)
                let kotlin_property = !g.java
                    && d.kind == Kind::Property
                    && d.name != name
                    && self.kotlin_accessors(&g, gi).iter().any(|(n, _)| n == name);
                (java_accessor || kotlin_property)
                    .then(|| (g.java, java_role(&d.name).map(|x| x.0)))
            })
        };
        if !v.iter().any(|r| aliased(r).is_some()) {
            return v;
        }
        let access = match f.access_at(i) {
            Access::Both if v.iter().any(|r| self.assign_operator_read(f, i, r)) => Access::Read,
            a => a,
        };
        v.into_iter()
            .filter(|r| match aliased(r) {
                None => true,
                Some((java, _)) if java == f.java => false,
                Some((true, role)) => role.is_some_and(|role| access.calls(role)),
                Some((false, _)) => true,
            })
            .collect()
    }

    /// Whether the use at name token `i` is `x.foo += 1` (or `-=`, `*=`, `/=`, `%=`) that Kotlin
    /// resolves to `operator fun plusAssign` (…) of the value `getter` returns, a member or a
    /// visible extension: `foo` is then only read and no setter is called. With only a `plus`
    /// (or none, as for numbers) `foo` is read and set. (With both Kotlin reports an ambiguity:
    /// no program to read.)
    fn assign_operator_read(&self, f: &FileInfo, i: usize, getter: &DeclRef) -> bool {
        let assign = match f.t(i + 1) {
            "+" => "plusAssign",
            "-" => "minusAssign",
            "*" => "timesAssign",
            "/" => "divAssign",
            "%" => "remAssign",
            _ => return false,
        };
        if f.t(i + 2) != "=" || f.t(i + 3) == "=" || f.end(i + 1) != f.start(i + 2) {
            return false;
        }
        let Some(t) = self.type_of_decl(getter) else {
            return false;
        };
        // the operand: the operator must take it, else (or when it cannot be told) `plus` and
        // the setter stay possible
        let end = f.expr_end(i + 3, f.toks.len());
        let rhs = self.type_of_expr(f, i + 3, end);
        self.operators(f, i, &t, assign)
            .iter()
            .any(|op| self.takes_operand(op, rhs.as_ref()) == Some(true))
    }

    /// The operators `name` of a value of type `t`: members and extensions visible at token `i`
    /// of `f` that are declared `operator` (a Java method of that name is one).
    fn operators(&self, f: &FileInfo, i: usize, t: &Ty, name: &str) -> Vec<DeclRef> {
        let operator = |r: &DeclRef| {
            self.decl(r)
                .is_some_and(|(g, gi)| g.java || g.syms.decls[gi].has_modifier("operator"))
        };
        let mut v = self.member_of(t, name, None);
        v.extend(self.extensions(f, name, Some(t), None, f.start(i)));
        v.retain(operator);
        v
    }

    /// Whether the operator `op` takes an operand of type `rhs`: its one parameter's type is
    /// read where it is declared; `None` when either type is not known.
    fn takes_operand(&self, op: &DeclRef, rhs: Option<&Ty>) -> Option<bool> {
        let (g, gi) = self.decl(op)?;
        let d = &g.syms.decls[gi];
        if d.params.len() != 1 {
            return Some(false);
        }
        let want = self.type_text(&g, &d.params[0].ty, d.offset, &g.type_params(d))?;
        Some(self.conforms(rhs?, &want))
    }

    /// How the use of the name token `i` of `f` touches `d` (the declaration searched for), when
    /// that is a property or an accessor: through an accessor call by its role, else from the
    /// code around it.
    fn access_of(&self, f: &FileInfo, i: usize, d: &DeclRef) -> Option<Access> {
        let (g, gi) = self.decl(d)?;
        let decl = &g.syms.decls[gi];
        let called = f.t(i + 1) == "(";
        if decl.kind == Kind::Property {
            // `Box(size = 1)` passes a value to the constructor: no read or write of the property
            if f.is_named_arg(i) {
                return None;
            }
            // a Kotlin property through its Java accessor call: the role of the accessor it
            // names (`@set:JvmName("assign")` is a setter), else its spelling's
            let role = (f.java && called)
                .then(|| {
                    self.kotlin_accessors(&g, gi)
                        .into_iter()
                        .find(|(n, _)| n == f.name(i))
                        .map(|(_, role)| role)
                        .or_else(|| java_role(f.name(i)).map(|(role, _)| role))
                })
                .flatten();
            return Some(match role {
                Some(role) => {
                    if role == Role::Set {
                        Access::Write
                    } else {
                        Access::Read
                    }
                }
                // `Type::foo` of a `val` cannot write
                _ => match f.access_at(i) {
                    Access::Both if !decl.mutable || self.assign_operator_read(f, i, d) => {
                        Access::Read
                    }
                    a => a,
                },
            });
        }
        let (prop, role) = g.java.then(|| self.java_property(&g, gi)).flatten()?;
        Some(if !f.property_spelling(i, &decl.name) {
            if role == Role::Set {
                Access::Write
            } else {
                Access::Read
            }
        } else {
            match f.access_at(i) {
                // `Prefs::url` of a getter with no setter cannot write
                // (only a `::` reference: `x.foo++` calls the setter, which may sit in a subclass)
                Access::Both
                    if f.t(i.wrapping_sub(1)) == ":" && !self.reference_has_setter(f, i, &g, gi, &prop)
                        || self.assign_operator_read(f, i, d) =>
                {
                    Access::Read
                }
                a => a,
            }
        })
    }

    /// Whether the Java property `prop` of the accessor at `di` of `f` has a setter in its
    /// class or a class above it.
    fn has_java_setter(&self, f: &FileInfo, di: usize, prop: &str) -> bool {
        let Some(class) = self.class_of(f, &f.syms.decls[di]) else {
            return false;
        };
        self.setter_in_hierarchy(&class, prop)
    }

    /// Whether the `Type::prop` reference at name token `i` of `f` has a setter: looked for from
    /// the class named before `::`, so that the getter in a parent and the setter in a child give
    /// the same answer whichever of them is searched; else from the accessor at `di` of `g`.
    fn reference_has_setter(&self, f: &FileInfo, i: usize, g: &FileInfo, di: usize, prop: &str) -> bool {
        if i >= 3
            && f.t(i - 1) == ":"
            && f.t(i - 2) == ":"
            && f.ident(i - 3)
            && let Some(Ty::Decl(c)) = self.type_text(f, f.name(i - 3), f.start(i - 3), &[])
        {
            return self.setter_in_hierarchy(&c, prop);
        }
        self.has_java_setter(g, di, prop)
    }

    /// Whether `class` or a class above it has the Java setter of the property `prop`.
    fn setter_in_hierarchy(&self, class: &DeclRef, prop: &str) -> bool {
        self.hierarchy_up(&Ty::Decl(class.clone())).into_iter().any(|t| {
            let Ty::Decl(c) = t else { return false };
            self.members(&c).iter().any(|(r, m)| {
                m.name.starts_with("set")
                    && self.decl(r).is_some_and(|(g, gi)| {
                        self.java_property(&g, gi) == Some((prop.to_string(), Role::Set))
                    })
            })
        })
    }

    /// `Type.name`: nested types, companion and object members, enum entries, Java statics.
    fn static_of(&self, class: &DeclRef, name: &str, args: Option<&Args>) -> Vec<DeclRef> {
        // Java's `Obj.INSTANCE`: the Kotlin object itself
        if name == "INSTANCE"
            && self.c.java_site.get()
            && !Self::is_java(class)
            && self.is_object(class)
        {
            return vec![class.clone()];
        }
        let mut scopes = vec![class.clone()];
        if let Some(c) = self.companion(class) {
            scopes.push(c);
        }
        for s in &scopes {
            let all = self.members(s);
            let found: Vec<(DeclRef, Decl)> = all
                .into_iter()
                .filter(|(_, d)| {
                    d.name == name
                        && (d.kind.is_type()
                            || s != class
                            || self.is_object(class)
                            || Self::is_java(class)
                            || d.container.is_some() && self.is_enum(class))
                })
                .collect();
            if let Some(v) = pick(found, args) {
                return v;
            }
        }
        if name == "Companion"
            && let Some(c) = self.companion(class)
        {
            return vec![c];
        }
        // Java statics and nested types of supertypes
        for t in self
            .hierarchy_up(&Ty::Decl(class.clone()))
            .into_iter()
            .skip(1)
        {
            if let Ty::Decl(r) = t {
                let found: Vec<(DeclRef, Decl)> = self
                    .members(&r)
                    .into_iter()
                    .filter(|(_, d)| d.name == name && (d.kind.is_type() || Self::is_java(&r)))
                    .collect();
                if let Some(v) = pick(found, args) {
                    return v;
                }
            }
        }
        Vec::new()
    }

    fn is_enum(&self, r: &DeclRef) -> bool {
        self.decl(r)
            .is_some_and(|(f, i)| f.syms.decls[i].kind == Kind::Enum)
    }

    /// Extension functions and properties named `name` visible in `f` whose receiver fits `t`
    /// (any receiver when `t` is not known).
    fn extensions(
        &self,
        f: &FileInfo,
        name: &str,
        t: Option<&Ty>,
        args: Option<&Args>,
        at: usize,
    ) -> Vec<DeclRef> {
        let enclosing: Vec<String> = f
            .classes_at(at)
            .into_iter()
            .map(|c| f.syms.decls[c].name.clone())
            .collect();
        let mut found = Vec::new();
        for (p, g, d) in self.index.named(name) {
            let reach = *p == f.path
                || d.container.is_none()
                    && (g.package == f.syms.package
                        || f.imports.stars.contains(&g.package)
                        || f.imports.named.get(name).is_some_and(|q| {
                            q.iter().any(|q| *q == format!("{}.{name}", g.package))
                        }))
                || d.container
                    .as_ref()
                    .is_some_and(|c| enclosing.iter().any(|e| **e == **c));
            if !reach || !matches!(d.kind, Kind::Fun | Kind::Property) || !visible(f, p, d) {
                continue;
            }
            let r = (p.clone(), d.offset);
            let Some((gf, gi)) = self.decl(&r) else {
                continue;
            };
            let gd = &gf.syms.decls[gi];
            let Some(recv) = gf.receiver_text(gd) else {
                continue;
            };
            if let Some(t) = t {
                let tp = gf.type_params(gd);
                let rt = self.type_text(&gf, &recv, gd.offset, &tp);
                if !rt.as_ref().is_some_and(|rt| self.conforms(t, rt)) {
                    continue;
                }
            }
            found.push((r, gd.clone()));
        }
        // the open file's own declarations may be newer than the index
        pick(found, args).unwrap_or_default()
    }

    /// Whether a value of type `t` can be passed where `want` is expected.
    fn conforms(&self, t: &Ty, want: &Ty) -> bool {
        match (t, want) {
            (_, Ty::Any) | (Ty::Any, _) => true,
            (Ty::All(v), _) => v.iter().any(|t| self.conforms(t, want)),
            (_, Ty::All(v)) => v.iter().all(|w| self.conforms(t, w)),
            (Ty::Lib(a, _), Ty::Lib(b, _)) => {
                a == b
                    || matches!(b.as_str(), "Any" | "Iterable" | "Collection")
                    || a.trim_start_matches("Mutable") == b.trim_start_matches("Mutable")
            }
            (Ty::Decl(_), Ty::Lib(b, _)) => b == "Any",
            (Ty::Decl(_), Ty::Decl(_)) => self.hierarchy_up(t).contains(want),
            _ => false,
        }
    }

    // ---------------------------------------------------------------- types of expressions

    /// Type of a declaration used as a value: a property's or a function's (its return type),
    /// a class used as a constructor, an object.
    fn type_of_decl(&self, r: &DeclRef) -> Option<Ty> {
        if let Some(t) = self.c.types.borrow().get(r) {
            return t.clone();
        }
        // `None` while it is worked out: a declaration whose type needs itself gets none
        self.c.types.borrow_mut().insert(r.clone(), None);
        let was_cut = self.c.cut.replace(false);
        let before = self.c.met_unknown.replace(false);
        let t = self.type_of_decl_uncached(r);
        let met = self.c.met_unknown.get();
        self.met(before);
        let cut = self.c.cut.replace(was_cut || self.c.cut.get());
        if met || t.is_none() && cut {
            // another one for Find usages ([`Cache::any_lambda`]), or cut short by the depth
            // guard: worked out again next time
            self.c.types.borrow_mut().remove(r);
        } else {
            self.c.types.borrow_mut().insert(r.clone(), t.clone());
        }
        t
    }

    /// Notes that an unknown lambda was met, if `met`.
    fn met(&self, met: bool) {
        if met {
            self.c.met_unknown.set(true);
        }
    }

    fn type_of_decl_uncached(&self, r: &DeclRef) -> Option<Ty> {
        let _g = self.guard()?;
        let (f, i) = self.decl(r)?;
        let d = &f.syms.decls[i];
        let tp = f.type_params(d);
        if d.kind.is_type() {
            Some(Ty::Decl(r.clone()))
        } else if !d.ty.is_empty() {
            self.type_text(&f, &d.ty, d.offset, &tp)
        } else {
            // `val x = expr`, `fun f() = expr`, `val vm by viewModels<T>()`
            let ti = f.tok_at(d.offset)?;
            let mut j = ti + 1;
            if f.t(j) == "(" {
                j = f.pair(j)? + 1;
            }
            match f.t(j) {
                "=" => {
                    let e = f.expr_end(j + 1, f.toks.len());
                    self.type_of_expr(&f, j + 1, e)
                }
                "by" => self.delegate_type(&f, j + 1),
                _ => None,
            }
        }
    }

    /// `by viewModels<T>()`, `by lazy { T() }`, `by inject<T>()`.
    fn delegate_type(&self, f: &FileInfo, j: usize) -> Option<Ty> {
        if f.t(j + 1) == "<" {
            let mut k = j + 2;
            let a = k;
            while k < f.toks.len() && f.t(k) != ">" && f.t(k) != "(" {
                k += 1;
            }
            let text = f.text[f.start(a)..f.end(k - 1)].to_string();
            return self.type_text(f, &text, f.start(j), &[]);
        }
        if f.t(j) == "lazy" && f.t(j + 1) == "{" {
            let close = f.pair(j + 1)?;
            return self.type_of_expr(f, j + 2, close);
        }
        None
    }

    fn local_type(&self, f: &FileInfo, l: &Local) -> Option<Ty> {
        let _g = self.guard()?;
        if let Some(t) = &l.ty
            && !t.is_empty()
        {
            // the type parameters of the function (or class) it is a parameter of, or is in
            let owner = f
                .syms
                .decls
                .iter()
                .position(|d| d.params.iter().any(|p| p.offset as usize == l.at))
                .or_else(|| f.fun_at(l.at))
                .or_else(|| f.classes_at(l.at).first().copied());
            let tp = owner
                .map(|i| f.type_params(&f.syms.decls[i]))
                .unwrap_or_default();
            return self.type_text(f, t, l.at, &tp);
        }
        let t = if let Some((open, pos)) = l.lambda {
            self.lambda_param(f, open, pos)?
        } else {
            let init = l.init?;
            if f.t(init) == "by" {
                return self.delegate_type(f, init + 1);
            }
            let e = f.expr_end(init, f.toks.len());
            let t = self.type_of_expr(f, init, e)?;
            if l.for_in { iter_elem(&t)? } else { t }
        };
        match l.component {
            Some(n) => self.component(&t, n),
            None => Some(t),
        }
    }

    /// The `n`-th component (`componentN()`, from 0) of a value of type `t`: of a `Pair`,
    /// `Triple` or map entry, or the `n`-th constructor parameter of a data class.
    fn component(&self, t: &Ty, n: usize) -> Option<Ty> {
        match t {
            Ty::Lib(name, _) => match name.as_str() {
                "Pair" | "Triple" | "Entry" => t.arg(n),
                _ if name.ends_with("List") || name.ends_with("Array") => elem(t),
                _ => None,
            },
            Ty::Decl(r) => {
                let (g, gi) = self.decl(r)?;
                let d = &g.syms.decls[gi];
                let p = d.params.get(n)?;
                self.type_text(&g, &p.ty, p.offset as usize, &g.type_params(d))
            }
            Ty::Any | Ty::All(_) => None,
        }
    }

    /// The type of the `pos`-th parameter (or `it`) of the lambda whose `{` is token `open`.
    fn lambda_param(&self, f: &FileInfo, open: usize, pos: usize) -> Option<Ty> {
        if open < 2 {
            return None;
        }
        let call = lambda_call(f, open)?;
        if !call.trailing {
            return self.fun_lambda_param(f, call.callee, call.name.as_deref(), call.index, pos);
        }
        let callee = call.callee;
        let name = f.t(callee);
        let recv = || {
            if callee > 0 && matches!(f.t(callee - 1), ".") {
                let mut e = callee - 1;
                if e > 0 && f.t(e - 1) == "?" {
                    e -= 1;
                }
                self.type_of_expr(f, f.expr_start(e), e)
            } else {
                None
            }
        };
        // a trailing lambda of a project function (one named like a library call too): its
        // last parameter's type
        if let Some(t) = self.fun_lambda_param(f, callee, None, None, pos) {
            return Some(t);
        }
        match name {
            // `let { }` with no `x.`: kotlinc's `T.let` on the innermost implicit receiver
            "let" | "also" | "takeIf" | "takeUnless" => {
                let dotted = callee > 0 && f.t(callee - 1) == ".";
                recv().or_else(|| (!dotted).then(|| self.this_type(f, callee))?)
            }
            "forEachIndexed" | "mapIndexed" | "filterIndexed" if pos == 1 => {
                recv().as_ref().and_then(iter_elem)
            }
            // `map.forEach { k, v -> }`: the key and the value
            "forEach"
                if f.locals
                    .iter()
                    .any(|l| l.lambda == Some((open, 1)) && l.component.is_none()) =>
            {
                recv()
                    .filter(|t| t.lib().is_some_and(|n| n.ends_with("Map")))
                    .and_then(|t| t.arg(pos))
                    .or_else(|| recv().as_ref().and_then(iter_elem))
            }
            "update" | "updateAndGet" | "getAndUpdate" | "collect" | "collectLatest" | "onEach"
            | "forEach" | "map" | "mapNotNull" | "filter" | "filterNot" | "first"
            | "firstOrNull" | "last" | "lastOrNull" | "single" | "singleOrNull" | "any" | "all"
            | "none" | "find" | "count" | "sortedBy" | "sortedByDescending" | "flatMap"
            | "associateBy" | "associateWith" | "groupBy" | "sumOf" | "maxByOrNull"
            | "minByOrNull" | "distinctBy" | "partition" | "indexOfFirst" | "takeWhile"
            | "dropWhile" | "mapTo" | "onSuccess" => recv().as_ref().and_then(iter_elem),
            _ => None,
        }
    }

    /// The `pos`-th input type of a function-typed parameter (`update: (ChatData) -> ChatData`)
    /// of the function called at token `callee`: by name, by position, or the last one.
    fn fun_lambda_param(
        &self,
        f: &FileInfo,
        callee: usize,
        name: Option<&str>,
        index: Option<usize>,
        pos: usize,
    ) -> Option<Ty> {
        let p = self.fun_param_inputs(f, callee, name, index)?;
        let part = split_top(&p.params).into_iter().nth(pos)?;
        let part = part
            .rsplit_once(':')
            .map_or(part.as_str(), |(_, t)| t)
            .trim()
            .to_string();
        self.fun_param_type(&p, &part)
    }

    /// The function-typed parameter a lambda goes to, of the function called at token `callee`
    /// (a project one): by name, by position, or the last one. A typealias is read through.
    fn fun_param_inputs(
        &self,
        f: &FileInfo,
        callee: usize,
        name: Option<&str>,
        index: Option<usize>,
    ) -> Option<FunParam> {
        if !f.ident(callee) {
            return None;
        }
        let Res::Decls(v) = self.resolve_tok(f, callee) else {
            return None;
        };
        let (g, gi) = self.decl(v.first()?)?;
        let d = &g.syms.decls[gi];
        let p = match (name, index) {
            (Some(n), _) => d.params.iter().find(|p| p.name == n)?,
            (None, Some(i)) => d.params.get(i)?,
            (None, None) => d.params.last()?,
        };
        let mut file = g.clone();
        let mut at = p.offset as usize;
        let mut tparams = g.type_params(d);
        let mut ty = p.ty.clone();
        let (mut subst, mut site) = (Vec::new(), None);
        // `b: Body` with `typealias Body = Html.() -> Unit`: read through aliases (multi-line,
        // generic `Body<Html>`, annotated `@Composable Body`, an alias of an alias), as kotlinc
        for _ in 0..8 {
            if let Some((receiver, params)) = fun_type_parts(&ty) {
                let (receiver, params) = (receiver.map(str::to_string), params.to_string());
                return Some(FunParam {
                    file,
                    at,
                    tparams,
                    receiver,
                    params,
                    subst,
                    site,
                });
            }
            let named = strip_type_decor(&ty);
            let (base, args) = match named.find('<') {
                Some(i) if named.ends_with('>') => {
                    (&named[..i], split_top(&named[i + 1..named.len() - 1]))
                }
                _ => (named, Vec::new()),
            };
            let r = self
                .visible_types(&file, base.trim(), at)
                .into_iter()
                .next()?;
            let (a, ai) = self.decl(&r)?;
            let alias = &a.syms.decls[ai];
            if alias.kind != Kind::TypeAlias {
                return None;
            }
            let own = a.type_params(alias);
            // `Body<Html>`: `T` of the alias stands for `Html`, spelled where `Body` is used
            subst = own
                .iter()
                .zip(args)
                .map(|((n, _), arg)| (n.clone(), arg))
                .collect();
            site = (!subst.is_empty()).then(|| (file.clone(), at, tparams.clone()));
            ty = a.alias_text(&r)?;
            // the alias's own type parameters stand for anything inside it
            tparams = own.into_iter().map(|(n, _)| (n, String::new())).collect();
            file = a;
            at = r.1;
        }
        None
    }

    /// The type of `text` spelled in the function type of `p`: a type parameter of a generic
    /// typealias is the type argument given where the alias is used.
    fn fun_param_type(&self, p: &FunParam, text: &str) -> Option<Ty> {
        let base = text.trim().trim_end_matches('?').trim();
        if let Some((_, arg)) = p.subst.iter().find(|(n, _)| n == base)
            && let Some((g, at, tp)) = &p.site
        {
            return self.type_text(g, arg, *at, tp);
        }
        self.type_text(&p.file, text, p.at, &p.tparams)
    }

    /// Implicit `this` receivers at `at` from `apply` / `run` / `with(x)` / `buildX` / `T.() -> R`
    /// lambdas, innermost first.
    fn lambda_receivers(&self, f: &FileInfo, ti: usize) -> Vec<Ty> {
        self.receivers_at(f, ti).0
    }

    /// [`Resolver::lambda_receivers`], and how many of them are inside the innermost lambda
    /// whose receiver's members are not known (`fun page(b: Html.() -> Unit)` with `Html` from
    /// a library, or a library call not known here): a call in it may be that receiver's
    /// member, so it is not taken for an outer receiver's or the class's.
    fn receivers_at(&self, f: &FileInfo, ti: usize) -> (Vec<Ty>, Option<usize>) {
        let mut out = Vec::new();
        let mut unknown = None;
        let mut i = ti;
        while let Some((open, _)) = f.block_around(i) {
            i = open;
            if open == 0 {
                break;
            }
            let mut u = false;
            let t = self.dsl_receiver(f, open, &mut u);
            if u && unknown.is_none() {
                unknown = Some(out.len());
            }
            if let Some(t) = t {
                out.push(t);
                continue;
            }
            let p = open - 1;
            // `x.apply { }`, `x.run { }`, `x.runCatching { }`, `with(x) { }`: x is `this`; one
            // whose members are not known here may own a call in the lambda
            let mut of_x = |t: Option<Ty>| {
                let known = match &t {
                    Some(Ty::Decl(_)) => true,
                    Some(Ty::Lib(n, _)) => known_members(n).is_some(),
                    _ => false,
                };
                if !known && unknown.is_none() {
                    unknown = Some(out.len());
                }
                t
            };
            let t = match f.t(p) {
                "apply" | "run" | "runCatching" if p > 0 && f.t(p - 1) == "." => {
                    let mut e = p - 1;
                    if e > 0 && f.t(e - 1) == "?" {
                        e -= 1;
                    }
                    of_x(self.type_of_expr(f, f.expr_start(e), e))
                }
                ")" => {
                    let o = f.pair(p).unwrap_or(p);
                    if o > 0 && f.t(o - 1) == "with" {
                        let a = split_args_tokens(f, o);
                        of_x(a.first().and_then(|&(s, e)| self.type_of_expr(f, s, e)))
                    } else {
                        None
                    }
                }
                "test" if p > 0 && f.t(p - 1) == "." => {
                    // Turbine: `flow.test { awaitItem() }`
                    let e = p - 1;
                    let flow = self.type_of_expr(f, f.expr_start(e), e);
                    flow.map(|t| Ty::Lib("Turbine".into(), vec![elem(&t).unwrap_or(Ty::Any)]))
                }
                _ => None,
            };
            if let Some(t) = t {
                out.push(t);
            }
        }
        (out, unknown)
    }

    /// The receiver of the lambda at `{` token `open` when it goes to a `T.() -> R` parameter
    /// of a project function, or to a known library call (`buildString`, `LazyColumn`).
    /// Sets `unknown` when that receiver's members are not known here.
    fn dsl_receiver(&self, f: &FileInfo, open: usize, unknown: &mut bool) -> Option<Ty> {
        let key = (f.path.clone(), f.start(open));
        if let Some((t, u, met)) = self.c.lambdas.borrow().get(&key) {
            self.met(*met);
            *unknown |= u;
            return t.clone();
        }
        let was_cut = self.c.cut.replace(false);
        let before = self.c.met_unknown.replace(false);
        let mut u = false;
        let t = self.dsl_receiver_uncached(f, open, &mut u);
        let met = self.c.met_unknown.get();
        self.met(before);
        // cut short by the depth guard: worked out again next time
        if !self.c.cut.replace(was_cut || self.c.cut.get()) {
            self.c.lambdas.borrow_mut().insert(key, (t.clone(), u, met));
        }
        *unknown |= u;
        t
    }

    fn dsl_receiver_uncached(&self, f: &FileInfo, open: usize, unknown: &mut bool) -> Option<Ty> {
        if f.java {
            return None;
        }
        let call = lambda_call(f, open)?;
        // a project function first, also one named like a library call (`run`)
        if let Some(p) = self.fun_param_inputs(f, call.callee, call.name.as_deref(), call.index) {
            let t = self.fun_param_type(&p, p.receiver.as_deref()?);
            // a receiver whose members are not known here: a call in the lambda may be its
            *unknown |= match &t {
                Some(Ty::Decl(_)) => false,
                Some(Ty::Lib(n, _)) => known_members(n).is_none(),
                _ => true,
            };
            return t;
        }
        let name = f.name(call.callee);
        if call.trailing
            && let Some(k) = known_lambda_call(name)
        {
            // a known library call: its receiver, or none (`measureTime`, `repeat`), which
            // keeps the class's members
            return k.receiver.map(|r| Ty::Lib(r.into(), Vec::new()));
        }
        // a library call not known here (`createHTML().head { }`): its lambda may have a
        // receiver whose members hide the class's, as kotlinc does, so a call in it stays
        // unresolved. Not a library call known to give no receiver (`items.forEach { }`), nor
        // `{ a -> }`, nor a declaration's body (`class A : B {`, `fun X.f() {`, `): a.T {`).
        let dotted = call.callee > 0 && f.t(call.callee - 1) == ".";
        *unknown |= call.trailing
            && !no_receiver_lambda(name)
            && !(call.callee > 0 && matches!(f.t(call.callee - 1), ":" | ","))
            && !(dotted && name.starts_with(char::is_uppercase))
            && !matches!(
                name,
                "get" | "set" | "init" | "field" | "by" | "constructor"
            )
            && !f
                .locals
                .iter()
                .any(|l| l.lambda.is_some_and(|(o, _)| o == open))
            && !f
                .syms
                .decls
                .iter()
                .any(|d| d.offset == f.start(call.callee))
            && matches!(self.resolve_tok(f, call.callee), Res::None | Res::Lib(_));
        None
    }

    /// `this` at a place: the innermost lambda receiver, else the enclosing class.
    fn this_type(&self, f: &FileInfo, ti: usize) -> Option<Ty> {
        if let Some(t) = self.lambda_receivers(f, ti).into_iter().next() {
            return Some(t);
        }
        let at = f.start(ti);
        if let Some(fi) = f.fun_at(at)
            && let Some(r) = f.receiver_text(&f.syms.decls[fi])
        {
            return self.type_text(f, &r, at, &f.type_params(&f.syms.decls[fi]));
        }
        f.classes_at(at)
            .first()
            .map(|&c| Ty::Decl((f.path.clone(), f.syms.decls[c].offset)))
    }

    /// Type of the expression over tokens `a..b`, from its last part.
    fn type_of_expr(&self, f: &FileInfo, a: usize, b: usize) -> Option<Ty> {
        let _g = self.guard()?;
        if a >= b {
            return None;
        }
        // `x as T`
        let mut depth = 0;
        let mut k = b;
        while k > a {
            k -= 1;
            k = f.string_pair(k).filter(|o| (a..k).contains(o)).unwrap_or(k);
            match f.t(k) {
                ")" | "]" | "}" => depth += 1,
                "(" | "[" | "{" => depth -= 1,
                "as" if depth == 0 => {
                    let mut s = k + 1;
                    if f.t(s) == "?" {
                        s += 1;
                    }
                    let text = f.text[f.start(s)..f.end(b - 1)].to_string();
                    return self.type_text(f, &text, f.start(s), &[]);
                }
                ":" if depth == 0 && k > a && f.t(k - 1) == "?" => {
                    return self
                        .type_of_expr(f, a, k - 1)
                        .or_else(|| self.type_of_expr(f, k + 1, b));
                }
                _ => {}
            }
        }
        let mut e = b;
        while e > a && matches!(f.t(e - 1), "!" | "?") {
            e -= 1;
        }
        let last = e.checked_sub(1)?;
        if last < a {
            return None;
        }
        match f.kind(last) {
            Some(Tok::Str) => return Some(Ty::Lib("String".into(), vec![])),
            Some(Tok::Num) => return Some(Ty::Lib(num_type(f.t(last), f.java).into(), vec![])),
            _ => {}
        }
        match f.t(last) {
            ")" => {
                let o = f.pair(last)?;
                if o > a && (f.ident(o - 1) || f.t(o - 1) == ">") {
                    let mut callee = o - 1;
                    let mut targs = None;
                    if f.t(callee) == ">" {
                        // `foo<T>()`
                        let mut k = callee;
                        while k > a && f.t(k) != "<" {
                            k -= 1;
                        }
                        targs = Some(f.text[f.start(k + 1)..f.end(callee - 1)].to_string());
                        callee = k.checked_sub(1)?;
                    }
                    return self.call_type(f, callee, o, targs);
                }
                if o >= a {
                    return self.type_of_expr(f, o + 1, last);
                }
                None
            }
            "}" => {
                let o = f.pair(last)?;
                if o > a && f.ident(o - 1) {
                    return self.call_type(f, o - 1, o, None);
                }
                if o > a && f.t(o - 1) == ")" {
                    let po = f.pair(o - 1)?;
                    if po > a && f.ident(po - 1) {
                        return self.call_type(f, po - 1, po, None);
                    }
                }
                None
            }
            "]" => {
                let o = f.pair(last)?;
                let base = self.type_of_expr(f, a, o)?;
                match base.lib() {
                    Some("Map" | "MutableMap" | "HashMap") => base.arg(1),
                    _ => elem(&base),
                }
            }
            "this" => self.this_type(f, last),
            "super" => {
                let c = f.classes_at(f.start(last)).first().copied()?;
                self.supertypes(&(f.path.clone(), f.syms.decls[c].offset))
                    .into_iter()
                    .next()
            }
            _ if f.ident(last) => match self.resolve_tok(f, last) {
                Res::Decls(v) => {
                    let r = v.first()?;
                    let (g, i) = self.decl(r)?;
                    let d = &g.syms.decls[i];
                    if d.kind.is_type() && d.kind != Kind::Object {
                        // `Type` used as a value: its companion
                        return self.companion(r).map(Ty::Decl);
                    }
                    self.type_of_decl(r)
                }
                Res::Local(at) => {
                    let l = f.locals.iter().find(|l| l.at == at)?;
                    self.local_type(f, l)
                }
                Res::None | Res::Lib(_) => {
                    if f.t(last) == "it" {
                        return self.it_type(f, last);
                    }
                    if f.t(last) == "entries"
                        && last > a + 1
                        && f.t(last - 1) == "."
                        && let Res::Decls(v) = self.resolve_tok(f, last - 2)
                        && let Some(e) = v.into_iter().find(|r| self.is_enum(r))
                    {
                        return Some(Ty::Lib("List".into(), vec![Ty::Decl(e)]));
                    }
                    // a library member of a known type
                    if last > a && f.t(last - 1) == "." {
                        let mut r = last - 1;
                        if r > 0 && f.t(r - 1) == "?" {
                            r -= 1;
                        }
                        let rt = self.type_of_expr(f, a, r)?;
                        return lib_member(&rt, f.t(last));
                    }
                    None
                }
            },
            _ => None,
        }
    }

    /// The type a call `callee(…)` returns (`callee` token, its `(` or `{` at `open`).
    fn call_type(
        &self,
        f: &FileInfo,
        callee: usize,
        open: usize,
        targs: Option<String>,
    ) -> Option<Ty> {
        let name = f.name(callee).to_string();
        match self.resolve_tok(f, callee) {
            Res::Decls(v) => {
                let r = v.first()?;
                let (g, i) = self.decl(r)?;
                let d = &g.syms.decls[i];
                if d.kind.is_type() {
                    return Some(Ty::Decl(r.clone()));
                }
                if d.kind == Kind::Fun {
                    return self.type_of_decl(r);
                }
                // Java's `box.getChild()` of a Kotlin property: its type for a getter, nothing
                // for a setter (not the `invoke` of the property's value)
                if f.java
                    && let Some((_, role)) = self
                        .kotlin_accessors(&g, i)
                        .into_iter()
                        .find(|(n, _)| *n == name)
                {
                    return if role == Role::Set {
                        None
                    } else {
                        self.type_of_decl(r)
                    };
                }
                // `useCase()`: a property whose class has an `operator fun invoke`
                let t = self.type_of_decl(r)?;
                let inv = self.member_of(&t, "invoke", None).into_iter().next()?;
                self.type_of_decl(&inv)
            }
            Res::Local(at) if f.locals.iter().any(|l| l.at == at && l.fun) => {
                self.local_type(f, f.locals.iter().find(|l| l.at == at)?)
            }
            _ => {
                if let Some(t) = &targs
                    && matches!(
                        name.as_str(),
                        "viewModels"
                            | "activityViewModels"
                            | "hiltViewModel"
                            | "viewModel"
                            | "inject"
                            | "get"
                            | "mockk"
                            | "mock"
                            | "spyk"
                            | "assertIs"
                            | "requireNotNull"
                    )
                {
                    return self.type_text(f, t, f.start(callee), &[]);
                }
                // `listOf<T>()`, `MutableStateFlow(x)`, `mutableStateOf(x)`: a holder of T
                let holder = match name.as_str() {
                    "listOf" | "emptyList" | "listOfNotNull" | "buildList" => Some("List"),
                    "mutableListOf" | "arrayListOf" => Some("MutableList"),
                    "setOf" | "emptySet" => Some("Set"),
                    "mutableSetOf" | "hashSetOf" => Some("MutableSet"),
                    "MutableStateFlow"
                    | "MutableSharedFlow"
                    | "StateFlow"
                    | "flowOf"
                    | "mutableStateOf"
                    | "MutableLiveData"
                    | "lazy"
                    | "Resettable"
                    | "CompletableDeferred" => Some(name.as_str()),
                    "assertNotNull" | "checkNotNull" | "requireNotNull" => Some(""),
                    _ => None,
                };
                if let Some(h) = holder {
                    let inner = match &targs {
                        Some(t) => self.type_text(f, t, f.start(callee), &[]),
                        None if f.t(open) == "(" => split_args_tokens(f, open)
                            .first()
                            .and_then(|&(s, e)| self.type_of_expr(f, s, e)),
                        None => None,
                    };
                    return if h.is_empty() {
                        inner
                    } else {
                        Some(Ty::Lib(h.to_string(), inner.into_iter().collect()))
                    };
                }
                // `Enum.entries`, `Enum.values()`
                if name == "values"
                    && callee > 1
                    && f.t(callee - 1) == "."
                    && f.ident(callee - 2)
                    && let Res::Decls(v) = self.resolve_tok(f, callee - 2)
                    && let Some(e) = v.into_iter().find(|r| self.is_enum(r))
                {
                    return Some(Ty::Lib("Array".into(), vec![Ty::Decl(e)]));
                }
                // `StringBuilder()`, `Handler(looper)`: a library class's constructor (a project
                // class or function was found above) gives that class
                if (callee == 0 || f.t(callee - 1) != ".")
                    && name.starts_with(char::is_uppercase)
                    && f.t(open) == "("
                    // not a Compose function, the one common imported upper-case call
                    && (java_twin(&name).is_some()
                        || f.imports
                            .named
                            .get(&name)
                            // Compose functions (androidx.compose, navigation-compose,
                            // accompanist): composables, not classes
                            .is_some_and(|q| {
                                let q = q.join(".");
                                !q.contains(".compose.") && !q.starts_with("com.google.accompanist.")
                            }))
                {
                    return Some(Ty::Lib(name.clone(), Vec::new()));
                }
                let recv = if callee > 0 && f.t(callee - 1) == "." {
                    let mut e = callee - 1;
                    if e > 0 && f.t(e - 1) == "?" {
                        e -= 1;
                    }
                    self.type_of_expr(f, f.expr_start(e), e)
                } else if name == "awaitItem" || name == "expectMostRecentItem" {
                    self.lambda_receivers(f, callee)
                        .into_iter()
                        .find(|t| t.lib() == Some("Turbine"))
                } else {
                    None
                };
                let recv = recv?;
                if name == "copy" && matches!(recv, Ty::Decl(_)) {
                    return Some(recv);
                }
                lib_member(&recv, &name)
            }
        }
    }

    /// `it` in a lambda without named parameters.
    fn it_type(&self, f: &FileInfo, ti: usize) -> Option<Ty> {
        let mut i = ti;
        while let Some((open, _)) = f.block_around(i) {
            i = open;
            let named = f
                .locals
                .iter()
                .any(|l| l.lambda.is_some_and(|(o, _)| o == open));
            if !named && open > 0 && !f.is_when_block(open) {
                let p = open - 1;
                let is_call = f.ident(p) || matches!(f.t(p), ")" | "@" | "=" | "(" | ",");
                if is_call && self.lambda_has_it(f, open) {
                    return self.lambda_param(f, open, 0);
                }
            }
        }
        None
    }

    /// Whether the lambda (or block) at `{` token `open` gives its body an `it`: not the body of
    /// `if`/`for`/`while`/`catch`, nor a receiver lambda (`apply`, `run`, `with`, `T.() -> R`) or
    /// one without parameters (`() -> R`).
    fn lambda_has_it(&self, f: &FileInfo, open: usize) -> bool {
        let mut callee = open - 1;
        if f.t(callee) == "@" && callee > 1 {
            callee -= 2;
        }
        if f.t(callee) == ")" {
            let Some(o) = f.pair(callee) else { return true };
            if o == 0 {
                return true;
            }
            callee = o - 1;
        }
        match f.t(callee) {
            "if" | "for" | "while" | "catch" | "when" => return false,
            _ => {}
        }
        if !f.ident(callee) {
            return true;
        }
        // a project function: the type of the parameter the lambda goes to
        let Res::Decls(v) = self.resolve_tok(f, callee) else {
            // a library call known to give no `it` (`launch`, `remember`, `Column`)
            return known_lambda_call(f.name(callee)).is_none_or(|k| k.it);
        };
        if v.is_empty() {
            return true;
        }
        self.fun_param_inputs(f, callee, None, None)
            .is_none_or(|p| !p.params.is_empty())
    }

    // ---------------------------------------------------------------- resolution

    /// What the name at byte `at` of `f` means.
    pub fn resolve(&self, f: &FileInfo, at: usize) -> Res {
        match f.tok_at(at) {
            Some(i) if f.ident(i) => self.resolve_tok(f, i),
            _ => Res::None,
        }
    }

    pub fn resolve_for_goto(&self, f: &FileInfo, at: usize) -> Res {
        let earlier = self.resolve(f, at);
        f.tok_at(at).and_then(|i| self.goto_chain(f, i, &earlier)).map_or(earlier, Res::Lib)
    }

    fn goto_chain(&self, f: &FileInfo, i: usize, earlier: &Res) -> Option<LibCall> {
        if i < 2 || !f.ident(i) || f.t(i - 1) != "." || matches!(f.t(i - 2), "?" | ".") {
            return None;
        }
        let dot = i - 1;
        if !matches!(earlier, Res::None | Res::Decls(_))
            || self.type_of_expr(f, f.expr_start(dot), dot).is_some()
        {
            return None;
        }
        let mut call = self.chain_call(f, i)?;
        let inner = self.lib_value(f, f.receiver_start(dot, true), dot)?;
        call.via = Some(Box::new(inner));
        call.chain_package = Some(f.syms.package.clone());
        if let Res::Decls(decls) = earlier {
            call.fallback_decls = decls.clone();
        }
        Some(call)
    }

    fn resolve_tok(&self, f: &FileInfo, i: usize) -> Res {
        // what the use site is (a Kotlin property's Java names count only from Java), for this
        // token: one in another file read on the way sets its own
        let outer = self.c.java_site.replace(f.java);
        let was = self.c.use_site.replace(Some((f.path.clone(), f.start(i))));
        let r = self.resolve_tok_at(f, i);
        self.c.use_site.replace(was);
        self.c.java_site.set(outer);
        r
    }

    fn resolve_tok_at(&self, f: &FileInfo, i: usize) -> Res {
        match self.resolve_tok_inner(f, i) {
            Res::Decls(v) => {
                let before = v.len();
                let mut v = self.by_accessor_use(f, i, v);
                // what the accessor names reached was no use here: as if they did not exist
                // (a Kotlin extension `fun P.getBar()` beside `val bar`)
                if v.is_empty() && before > 0 && !self.c.no_accessors.get() {
                    self.c.no_accessors.set(true);
                    if let Res::Decls(again) = self.resolve_tok_inner(f, i) {
                        v = self.by_accessor_use(f, i, again);
                    }
                    self.c.no_accessors.set(false);
                }
                match v.len() {
                    0 => Res::None,
                    1 => Res::Decls(v),
                    _ => Res::Decls(self.by_arg_types(f, i, v)),
                }
            }
            r => r,
        }
    }

    /// `x.name(…)` on a value of library type `class`: the call as [`LibCall`].
    fn lib_call(&self, f: &FileInfo, i: usize, class: &str, name: &str) -> LibCall {
        let class = class.split('<').next().unwrap_or(class).trim().to_string();
        // `NotificationCompat.Builder`: the import of `NotificationCompat`, then `.Builder`; a
        // name that starts with a package is qualified already
        let first = class.split('.').next().unwrap_or(&class);
        let qualified = f
            .imports
            .named
            .get(first)
            .and_then(|v| v.first().cloned())
            .map(|q| format!("{q}{}", &class[first.len()..]))
            .or_else(|| {
                (class.contains('.') && class.starts_with(char::is_lowercase))
                    .then(|| class.clone())
            });
        // `getSystemService<T>(…)`: the arguments follow the type arguments; a `<` that is a
        // less-than (`x.size < foo(1)`) leaves the name without arguments
        let mut open = i + 1;
        if f.t(open) == "<" && !f.java {
            let mut depth = 0;
            let mut k = open;
            while k < f.toks.len() {
                match f.t(k) {
                    "<" => depth += 1,
                    ">" => depth -= 1,
                    // a `<` that is a less-than ends at `&&`, `||` or `?` (`x.size < y && z > (1)`)
                    "(" | ")" | "{" | "}" | "=" | ";" | "&&" | "||" | "?" => break,
                    _ => {}
                }
                k += 1;
                if depth == 0 {
                    break;
                }
            }
            if depth == 0 {
                open = k;
            }
        }
        // a trailing lambda after the parentheses (or instead of them) is one more argument
        let after = if f.t(open) == "(" {
            f.pair(open).map_or(open, |c| c + 1)
        } else {
            open
        };
        // on the next line, a `{` is a block of its own, not this call's lambda
        let lambda = f.t(after) == "{"
            && after > 0
            && !f.text[f.start(after - 1)..f.start(after)].contains('\n');
        let args = (f.t(open) == "(" || lambda).then(|| {
            let parens = if f.t(open) == "(" {
                split_args_tokens(f, open)
            } else {
                Vec::new()
            };
            parens
                .into_iter()
                .map(|(s, e)| {
                    if f.t(s + 1) == "=" {
                        return Vec::new(); // a named argument
                    }
                    let Some(ty) = self.type_of_expr(f, s, e) else {
                        return Vec::new();
                    };
                    let mut names: Vec<String> = Vec::new();
                    for t in self.hierarchy_up(&ty) {
                        let n = match &t {
                            Ty::Lib(n, _) => Some(n.clone()),
                            Ty::Decl(r) => self.decl(r).map(|(g, gi)| g.syms.decls[gi].name.clone()),
                            _ => None,
                        };
                        if let Some(n) = n.filter(|n| !names.contains(n)) {
                            names.push(n);
                        }
                    }
                    names
                })
                .chain(lambda.then(Vec::new))
                .collect()
        });
        // an imported class that shares a Kotlin type's name (a library `Result`) is that class
        // in Java, String, CharSequence, Number and Object are the java.lang classes
        let java_lang = f.java && matches!(class.as_str(), "String" | "CharSequence" | "Number" | "Object");
        let qualified = qualified.or_else(|| java_lang.then(|| format!("java.lang.{class}")));
        let builtin = qualified.is_none() && is_kotlin_type(&class) && java_twin(&class).is_none();
        let qualified = qualified.or_else(|| java_twin(&class).map(String::from));
        LibCall {
            class: class.rsplit('.').next().unwrap_or(&class).to_string(),
            qualified,
            stars: f.imports.stars.clone(),
            member: name.to_string(),
            args,
            // a Kotlin type with a Java twin (ArrayList, StringBuilder, Exception…) has the Java
            // class's members: looked up there like any SDK class
            builtin,
            java: f.java,
            fallback: false,
            ..Default::default()
        }
    }

    /// Overloads with the same number of arguments: the ones whose parameter types take the
    /// arguments' types (when those are known).
    fn by_arg_types(&self, f: &FileInfo, i: usize, v: Vec<DeclRef>) -> Vec<DeclRef> {
        let mut open = i + 1;
        // `foo<T>(…)`: the arguments follow the type arguments
        if f.t(open) == "<" && !f.java {
            let mut depth = 0;
            while open < f.toks.len() {
                match f.t(open) {
                    "<" => depth += 1,
                    ">" => depth -= 1,
                    "(" | ")" | "{" | "}" | "=" | ";" => return v,
                    _ => {}
                }
                open += 1;
                if depth == 0 {
                    break;
                }
            }
        }
        if f.t(open) != "(" {
            return v;
        }
        let args: Vec<Option<Ty>> = split_args_tokens(f, open)
            .into_iter()
            .map(|(s, e)| {
                if is_comparison(f, s, e) {
                    Some(Ty::Lib("Boolean".into(), Vec::new()))
                } else if f.t(s + 1) == "=" {
                    None // a named argument
                } else {
                    self.type_of_expr(f, s, e)
                }
            })
            .collect();
        if args.iter().all(Option::is_none) {
            return v;
        }
        let ok: Vec<DeclRef> = v
            .iter()
            .filter(|r| {
                let Some((g, gi)) = self.decl(r) else {
                    return true;
                };
                let d = &g.syms.decls[gi];
                // Java calls a Kotlin extension property's accessor with the receiver first, then
                // a setter's value: `getSize("abc")` and `getSize(7)` are two properties
                if d.kind == Kind::Property
                    && f.java
                    && let Some(recv) = g.receiver_text(d)
                {
                    let mut params = vec![recv];
                    if args.len() == 2 {
                        params.push(d.ty.clone());
                    }
                    return args.iter().zip(&params).all(|(a, pt)| match a {
                        None => true,
                        Some(a) => self
                            .type_text(&g, pt, d.offset, &[])
                            .is_none_or(|pt| self.conforms(a, &pt)),
                    });
                }
                if d.kind != Kind::Fun {
                    return true;
                }
                let tp = g.type_params(d);
                args.iter().zip(&d.params).all(|(a, p)| match a {
                    None => true,
                    Some(a) => self
                        .type_text(&g, &p.ty, p.offset as usize, &tp)
                        .is_none_or(|pt| self.conforms(a, &pt)),
                })
            })
            .cloned()
            .collect();
        if ok.is_empty() { v } else { ok }
    }

    fn resolve_tok_inner(&self, f: &FileInfo, i: usize) -> Res {
        #[cfg(test)]
        self.c.resolved.set(self.c.resolved.get() + 1);
        let Some(_g) = self.guard() else {
            return Res::None;
        };
        let name = f.name(i).to_string();
        let at = f.start(i);
        // its own declaration
        if f.syms.decls.iter().any(|d| d.offset == at) {
            return Res::Decls(vec![(f.path.clone(), at)]);
        }
        if f.locals.iter().any(|l| l.at == at) {
            return Res::Local(at);
        }
        // `import a.b.C` / `package a.b`
        let line_start = f.text[..at].rfind('\n').map_or(0, |n| n + 1);
        let line = f.text[line_start..].trim_start();
        if line.starts_with("package ") {
            return Res::None;
        }
        if line.starts_with("import ") {
            let mut parts = Vec::new();
            let mut k = f
                .tok_at(line_start + (f.text[line_start..].len() - line.len()))
                .unwrap_or(i)
                + 1;
            if f.t(k) == "static" {
                k += 1;
            }
            while k <= i {
                if f.t(k) != "." {
                    parts.push(f.name(k).to_string());
                }
                k += 1;
            }
            let fqn = parts.join(".");
            let v = self.by_fqn(&fqn);
            return if v.is_empty() {
                Res::None
            } else {
                Res::Decls(v)
            };
        }
        let args = self.call_args(f, i);
        // a named argument: `Foo(name = …)`, `x.copy(name = …)`
        if f.is_named_arg(i)
            && let Some(r) = self.named_arg(f, i, &name)
        {
            return r;
        }
        let prev = if i > 0 { f.t(i - 1) } else { "" };
        // `Type::name`, `value::name`, `::name`
        if prev == ":" && i > 1 && f.t(i - 2) == ":" {
            let e = i - 2;
            let outer = self.c.reference.replace(Some(name.clone()));
            let r = if e == 0 || !(f.ident(e - 1) || matches!(f.t(e - 1), ")" | "]" | "this" | ">"))
            {
                self.unqualified(f, i, &name, None)
            } else {
                self.qualified(f, i, &name, e, None)
            };
            self.c.reference.replace(outer);
            return r;
        }
        if prev == "." {
            let mut e = i - 1;
            if e > 0 && f.t(e - 1) == "?" {
                e -= 1;
            }
            if e > 0 && f.t(e - 1) == "." {
                return Res::None; // `..` range
            }
            return self.qualified(f, i, &name, e, args.as_ref());
        }
        self.unqualified(f, i, &name, args.as_ref())
    }

    /// The arguments when the name is called: `name(…)`, `name { }`, `name<T>(…)`.
    fn call_args(&self, f: &FileInfo, i: usize) -> Option<Args> {
        let mut j = i + 1;
        if f.t(j) == "<" && !f.java {
            let mut depth = 0;
            while j < f.toks.len() {
                match f.t(j) {
                    "<" => depth += 1,
                    ">" => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    "(" | ")" | "{" | "}" | "=" | ";" => return None,
                    _ => {}
                }
                j += 1;
            }
            j += 1;
        }
        let mut a = Args::default();
        if f.t(j) == "(" {
            let parts = split_args_tokens(f, j);
            a.count = parts.len();
            for (s, _) in &parts {
                if f.ident(*s) && f.t(s + 1) == "=" && f.t(s + 2) != "=" {
                    a.named.push(f.name(*s).to_string());
                }
            }
            j = f.pair(j)? + 1;
        } else if f.t(j) != "{" || f.newline_before(j) || f.java {
            return None;
        }
        if f.t(j) == "{" && !f.newline_before(j) && !f.java {
            a.count += 1;
            a.lambda = true;
        }
        a.end = if a.lambda { f.pair(j).map(|c| c + 1) } else { Some(j) };
        Some(a)
    }

    /// The name before the `(` of the call that token `i` is an argument of.
    fn callee_of_arg(&self, f: &FileInfo, i: usize) -> Option<usize> {
        let mut k = i;
        let mut depth = 0;
        let open = loop {
            if k == 0 {
                return None;
            }
            k -= 1;
            if let Some(o) = f.string_pair(k) {
                if o > k {
                    return None; // `i` is in a template of this string
                }
                k = o;
            }
            match f.t(k) {
                ")" | "]" | "}" => depth += 1,
                "[" | "{" => {
                    if depth == 0 {
                        return None;
                    }
                    depth -= 1
                }
                "(" => {
                    if depth == 0 {
                        break k;
                    }
                    depth -= 1
                }
                _ => {}
            }
        };
        (open > 0 && f.ident(open - 1)).then(|| open - 1)
    }

    /// The local name declared at `t` (a parameter, a local variable), not a project declaration.
    fn local_at(&self, t: &DeclRef) -> Option<String> {
        let f = self.file(&t.0)?;
        let l = f.locals.iter().find(|l| l.at == t.1)?;
        let decl = f.syms.decls.iter().any(|d| d.offset == t.1);
        (!decl).then(|| l.name.clone())
    }

    /// The function or class whose parameter is declared at `t`.
    fn param_owner(&self, t: &DeclRef) -> Option<DeclRef> {
        let f = self.file(&t.0).filter(|f| !f.java)?; // (a Java call cannot name one)
        let has = |d: &&Decl| d.params.iter().any(|p| p.offset as usize == t.1);
        let d = f.syms.decls.iter().find(has)?;
        Some((t.0.clone(), d.offset))
    }

    /// Nothing outside its file can name `t`: a local variable, a lambda's parameter. (A
    /// function's parameter can be named at a call.)
    pub fn stays_in_file(&self, t: &DeclRef) -> bool {
        self.local_at(t).is_some() && self.param_owner(t).is_none()
    }

    /// Token `i` names a parameter of `owner` at a call: `limit` in `first(limit = 3)`.
    fn names_param_of(&self, f: &FileInfo, i: usize, owner: &DeclRef) -> bool {
        !f.java
            && f.is_named_arg(i)
            && self.callee_of_arg(f, i).is_some_and(
                |c| matches!(self.resolve_tok(f, c), Res::Decls(v) if v.contains(owner)),
            )
    }

    fn named_arg(&self, f: &FileInfo, i: usize, name: &str) -> Option<Res> {
        let callee = self.callee_of_arg(f, i)?;
        if f.kind(callee) == Some(Tok::Annotation) {
            return Some(Res::None);
        }
        let class = if f.t(callee) == "copy" && callee > 0 && f.t(callee - 1) == "." {
            let mut e = callee - 1;
            if e > 0 && f.t(e - 1) == "?" {
                e -= 1;
            }
            match self.type_of_expr(f, f.expr_start(e), e) {
                Some(Ty::Decl(r)) => Some(r),
                _ => None,
            }
        } else {
            match self.resolve_tok(f, callee) {
                Res::Decls(v) => v.into_iter().find(|r| {
                    self.decl(r)
                        .is_some_and(|(g, gi)| g.syms.decls[gi].kind.is_type())
                }),
                // a local function's parameter is in its `( … )`
                Res::Local(at) => {
                    let open = f.tok_at(at).map_or(0, |n| n + 1);
                    let ps = f.start(open)..f.pair(open).map_or(0, |c| f.end(c));
                    let p = f.locals.iter().find(|l| l.name == name && ps.contains(&l.at));
                    return Some(p.map_or(Res::None, |p| Res::Local(p.at)));
                }
                _ => None,
            }
        };
        let Some(class) = class else {
            return Some(Res::None); // a function's parameter
        };
        let found: Vec<DeclRef> = self
            .members(&class)
            .into_iter()
            .filter(|(_, d)| d.name == name && d.kind == Kind::Property)
            .map(|(r, _)| r)
            .collect();
        Some(if found.is_empty() {
            Res::None
        } else {
            Res::Decls(found)
        })
    }

    fn unqualified(&self, f: &FileInfo, i: usize, name: &str, args: Option<&Args>) -> Res {
        let at = f.start(i);
        let call = args.is_some() || i > 1 && f.t(i - 1) == ":" && f.t(i - 2) == ":";
        if let Some(l) = f.local(name, at, call, args) {
            return Res::Local(l.at);
        }
        if name == "it" || name == "this" {
            return Res::None;
        }
        let looks_type = name.starts_with(char::is_uppercase);
        // members of `apply` / `with` receivers, of an extension's receiver, of the classes
        let (mut receivers, unknown) = self.receivers_at(f, i);
        if let Some(fi) = f.fun_at(at)
            && let Some(r) = f.receiver_text(&f.syms.decls[fi])
            && let Some(t) = self.type_text(f, &r, at, &f.type_params(&f.syms.decls[fi]))
        {
            receivers.push(t);
        }
        // in a library DSL lambda a name may be its receiver's member, which kotlinc picks
        // before the class's, an outer receiver's and a top-level one: unresolved beats wrong.
        // A type in a type position (`x: T`, `as T`, `List<T>`) is never a member.
        let hidden = unknown.is_some() && !type_position(f, i);
        self.met(hidden);
        let class_calls = !hidden || self.c.any_lambda.get();
        for (k, t) in receivers.iter().enumerate() {
            // a member of a library receiver (`append` in `buildString { }`); one on `Modifier`
            // (`weight` in `Row { }`) needs a `Modifier` before it: a bare call is not it
            if let Ty::Lib(n, _) = t
                && match args {
                    Some(_) => {
                        !MODIFIER_SCOPES.contains(&n.as_str())
                            && known_members(n).is_some_and(|m| m.contains(&name))
                    }
                    None => known_properties(n).contains(&name),
                }
            {
                return Res::None;
            }
            let v = self.member_of(t, name, args);
            if !v.is_empty() {
                let outer = unknown.is_some_and(|u| k >= u);
                return if class_calls || !outer {
                    Res::Decls(v)
                } else {
                    Res::None
                };
            }
        }
        for c in f.classes_at(at) {
            let r = (f.path.clone(), f.syms.decls[c].offset);
            let v = self.member_of(&Ty::Decl(r.clone()), name, args);
            if !v.is_empty() {
                return if class_calls {
                    Res::Decls(v)
                } else {
                    Res::None
                };
            }
            // companion members and nested types of the class and the classes above it
            for t in self.hierarchy_up(&Ty::Decl(r.clone())) {
                if let Ty::Decl(t) = t {
                    let v = self.static_of(&t, name, args);
                    if !v.is_empty() {
                        return if class_calls {
                            Res::Decls(v)
                        } else {
                            Res::None
                        };
                    }
                }
            }
            if self.is_object(&r) || f.syms.decls[c].has_modifier("companion") {
                continue;
            }
        }
        // an extension called on an implicit receiver: like kotlinc, it beats a top-level
        // function of the same name (`fun stage()` and `fun Job.stage()`, called in `Job`)
        let classes = f.classes_at(at);
        let this: Vec<Ty> = receivers
            .iter()
            .cloned()
            .chain(
                classes
                    .iter()
                    .map(|&c| Ty::Decl((f.path.clone(), f.syms.decls[c].offset))),
            )
            .collect();
        for (k, t) in this.iter().enumerate() {
            let v = self.extensions(f, name, Some(t), args, at);
            if !v.is_empty() {
                let outer = unknown.is_some_and(|u| k >= u);
                return if class_calls || !outer {
                    Res::Decls(v)
                } else {
                    Res::None
                };
            }
        }
        // like kotlinc: with an implicit receiver, the library's `T.run { }` (`let`, `apply`,
        // ...) on it beats a top-level project function of that name
        if args.is_some() && any_receiver_scope_fn(name) && (unknown.is_some() || !this.is_empty())
        {
            return Res::None;
        }
        if !class_calls {
            return Res::None;
        }
        if looks_type || args.is_some() {
            let types = self.visible_types(f, name, at);
            let funs = self.top_level(f, name, false);
            let funs: Vec<DeclRef> = funs
                .into_iter()
                .filter(|r| {
                    self.decl(r).is_some_and(|(g, gi)| {
                        let d = &g.syms.decls[gi];
                        d.kind == Kind::Fun
                            && g.receiver_text(d).is_none()
                            && args.is_none_or(|a| fits(d, a))
                    })
                })
                .collect();
            let funs = plain_first(funs, |r| {
                self.decl(r)
                    .is_some_and(|(g, gi)| g.syms.decls[gi].params.iter().any(is_vararg))
            });
            if args.is_some() && !funs.is_empty() && (types.is_empty() || !looks_type) {
                return Res::Decls(funs);
            }
            if !types.is_empty() {
                return Res::Decls(types);
            }
            if !funs.is_empty() {
                return Res::Decls(funs);
            }
        }
        if args.is_none() {
            // a top-level property or object (an upper-case one too: a constant, an enum entry)
            let v: Vec<DeclRef> = self
                .top_level(f, name, false)
                .into_iter()
                .chain(self.top_level(f, name, true))
                .filter(|r| {
                    self.decl(r).is_some_and(|(g, gi)| {
                        let d = &g.syms.decls[gi];
                        g.receiver_text(d).is_none()
                            && (d.kind == Kind::Property
                                || d.kind == Kind::Object
                                || d.kind.is_type())
                    })
                })
                .collect();
            if !v.is_empty() {
                return Res::Decls(v);
            }
        }
        // nothing in the project: a member the class inherits from a library supertype
        // (`finish()` in an Activity), looked up in its source
        if !looks_type && !any_receiver_scope_fn(name) {
            for &c in &classes {
                let t = Ty::Decl((f.path.clone(), f.syms.decls[c].offset));
                if let Some(call) = self.inherited_lib_call(f, i, &t, name) {
                    return Res::Lib(call);
                }
            }
        }
        Res::None
    }

    /// `name` on project type `t` taken as a member of its nearest library supertype (not a
    /// Kotlin type), marked to fall back to the name search when the library has none.
    fn inherited_lib_call(&self, f: &FileInfo, i: usize, t: &Ty, name: &str) -> Option<LibCall> {
        let lib = self.hierarchy_up(t).into_iter().find_map(|s| match s {
            Ty::Lib(n, _) if n != "Any" && !is_kotlin_type(&n) => Some(n),
            _ => None,
        })?;
        let mut call = self.lib_call(f, i, &lib, name);
        call.fallback = true;
        Some(call)
    }

    /// Only complete calls and immutable locals initialized by them seed a chain.
    fn lib_value(&self, f: &FileInfo, a: usize, b: usize) -> Option<LibCall> {
        let _g = self.guard()?;
        let last = b.checked_sub(1).filter(|&i| i >= a)?;
        if f.t(a) == "(" && f.pair(a) == Some(last) {
            return self.lib_value(f, a + 1, last);
        }
        if a == last {
            let l = f.local(f.name(a), f.start(a), false, None)?;
            let decl = f.tok_at(l.at)?;
            if l.ty.as_ref().is_some_and(|t| !t.is_empty())
                || decl == 0 || f.t(decl - 1) != "val" || l.component.is_some()
                || self.local_may_refine(f, a, l.at)
            {
                return None;
            }
            let init = l.init.filter(|&k| f.t(k) != "by")?;
            let end = f.expr_end(init, f.toks.len());
            return self.lib_value(f, init, end);
        }
        let callee = (a + 1..last).rev().find(|&i| {
            f.ident(i) && self.call_args(f, i).is_some_and(|args| args.end == Some(b))
        })?;
        let mut call = self.chain_call(f, callee)?;
        let dot = callee - 1;
        if f.t(dot) != "." || f.t(dot.saturating_sub(1)) == "?"
            || f.receiver_start(dot, true) != a
        {
            return None;
        }
        let resolved = self.resolve_tok(f, callee);
        if matches!(&resolved, Res::Lib(c) if c.builtin) {
            return None;
        }
        if self.type_of_expr(f, f.expr_start(dot), dot).is_none()
            && let Some(inner) = self.lib_value(f, a, dot)
        {
            call.via = Some(Box::new(inner));
            return Some(call);
        }
        if dot == a + 1 && let Some(l) = f.local(f.name(a), f.start(a), false, None) {
            if !matches!(resolved, Res::Lib(c) if !c.fallback) || self.local_may_refine(f, a, l.at) {
                return None;
            }
            call.qualified = Some(f.chain_type(l.ty.as_deref()?, l.at)?);
            return Some(call);
        }
        if !matches!(resolved, Res::Decls(_) | Res::Local(_))
            && (a..dot).all(|k| f.ident(k) || f.t(k) == ".")
            && !self.chain_head_is_bound(f, a)
        {
            let receiver: String = (a..dot).map(|k| f.t(k)).collect();
            if receiver.split('.').all(|p| p.starts_with(char::is_lowercase)) {
                call.top_level = Some(format!("{receiver}.{}", call.member));
                return Some(call);
            }
        }
        None
    }

    fn chain_call(&self, f: &FileInfo, i: usize) -> Option<LibCall> {
        if !f.java && f.chain_in_lambda(i) {
            return None;
        }
        let args = match self.call_args(f, i) {
            Some(args) if args.end.is_some() => Some(vec![Vec::new(); args.count]),
            Some(_) => return None,
            None if matches!(f.t(i + 1), "(" | "{" | "<" | ".") => return None,
            None => None,
        };
        let name = f.name(i);
        let Imports { named, stars } = f.read_imports(true);
        Some(LibCall {
            member: name.to_string(), args, stars, java: f.java,
            fallback: !f.java && (any_receiver_scope_fn(name) || named.contains_key(name)
                || f.local_extension_in_scope(name, i)
                || !self.extensions(f, name, None, None, f.start(i)).is_empty()
                || f.chain_dispatch_competes(i, |d| f.receiver_text(d).is_some())
                || self.member_extension(name)),
            ..Default::default()
        })
    }

    /// A project extension of this name declared in a class: an implicit receiver (an extension
    /// function or a scope of that class) may bring it into scope from another file.
    fn member_extension(&self, name: &str) -> bool {
        self.index.named(name).any(|(p, _, d)| {
            d.container.is_some() && self.file(p).is_some_and(|g| g.receiver_text(d).is_some())
        })
    }

    /// The local's type may be narrowed before this use: a cast or check (`chain_may_refine`), or
    /// an earlier call on it to a project extension function (its contract can imply a subclass).
    fn local_may_refine(&self, f: &FileInfo, site: usize, declaration: usize) -> bool {
        let from = f.toks.partition_point(|t| t.range.start <= declaration);
        f.chain_may_refine(site, declaration)
            || (from..site).any(|k| {
                f.name(k) == f.name(site) && f.t(k + 1) == "." && f.ident(k + 2)
                    && self.index.named(f.name(k + 2)).any(|(p, _, d)| {
                        d.kind == Kind::Fun && self.file(p).is_some_and(|g| g.receiver_text(d).is_some())
                    })
            })
    }

    fn chain_head_is_bound(&self, f: &FileInfo, i: usize) -> bool {
        let name = f.name(i);
        let imports = f.read_imports(true);
        !imports.stars.is_empty() || imports.named.contains_key(name)
            || imports.named.values().flatten().any(|p| p.rsplit('.').next() == Some(name))
            || f.local(name, f.start(i), false, None).is_some() || !matches!(self.resolve_tok(f, i), Res::None)
            || f.chain_dispatch_competes(i, |d| d.kind == Kind::Property)
            || self.index.named(name).any(|(_, _, d)| d.kind == Kind::Property)
    }

    /// Whether `name` is a member extension on `Modifier` of a library lambda's receiver
    /// around token `i` ([`MODIFIER_SCOPES`]).
    fn in_modifier_scope(&self, f: &FileInfo, i: usize, name: &str) -> bool {
        let of = |n: &str| {
            MODIFIER_SCOPES.contains(&n) && known_members(n).is_some_and(|m| m.contains(&name))
        };
        MODIFIER_SCOPES.iter().any(|n| of(n))
            && self.receivers_at(f, i).0.iter().any(|t| t.lib().is_some_and(of))
    }

    fn qualified(
        &self,
        f: &FileInfo,
        i: usize,
        name: &str,
        dot: usize,
        args: Option<&Args>,
    ) -> Res {
        let start = f.expr_start(dot);
        if start >= dot {
            return Res::None;
        }
        // `pkg.a.Type` / `pkg.fn`
        let path: Option<Vec<&str>> = (start..dot)
            .map(|k| {
                if f.t(k) == "." {
                    Some(None)
                } else if f.ident(k) {
                    Some(Some(f.name(k)))
                } else {
                    None
                }
            })
            .collect::<Option<Vec<_>>>()
            .map(|v| v.into_iter().flatten().collect());
        if let Some(segs) = &path
            && segs
                .first()
                .is_some_and(|s| s.starts_with(char::is_lowercase))
            && self.is_package(&segs.join("."))
            && f.local(segs[0], f.start(start), false, None).is_none()
        {
            let mut v = self.by_fqn(&format!("{}.{name}", segs.join(".")));
            v.retain(|r| {
                self.decl(r)
                    .is_some_and(|(g, gi)| visible(f, &r.0, &g.syms.decls[gi]))
            });
            return if v.is_empty() {
                Res::None
            } else {
                Res::Decls(v)
            };
        }
        // `Type.name` (a type's name starts upper-case: `value.name` is not probed, so a chain
        // `a.b.c.d` resolves each link once, not twice)
        if dot == start + 1 || f.t(dot - 1) != ")" {
            let last = dot - 1;
            if f.ident(last) && f.name(last).starts_with(char::is_uppercase) {
                let r = self.resolve_tok(f, last);
                if let Res::Decls(v) = &r
                    && let Some(t) = v.iter().find(|r| {
                        self.decl(r)
                            .is_some_and(|(g, gi)| g.syms.decls[gi].kind.is_type())
                    })
                {
                    let s = self.static_of(t, name, args);
                    if !s.is_empty() {
                        return Res::Decls(s);
                    }
                    if self.is_object(t) {
                        let m = self.member_of(&Ty::Decl(t.clone()), name, args);
                        if !m.is_empty() {
                            return Res::Decls(m);
                        }
                    }
                    // `Type::member`: a reference to the member of its values
                    if f.t(dot) == ":" && !self.is_object(t) {
                        let m = self.member_of(&Ty::Decl(t.clone()), name, args);
                        if !m.is_empty() {
                            return Res::Decls(m);
                        }
                    }
                    if !self.is_object(t) {
                        // `fun Foo.Companion.create()`
                        if let Some(c) = self.companion(t) {
                            let e = self.extensions(f, name, Some(&Ty::Decl(c)), args, f.start(i));
                            if !e.is_empty() {
                                return Res::Decls(e);
                            }
                        }
                        return Res::None;
                    }
                }
            }
        }
        // `value.name`
        let t = self.type_of_expr(f, start, dot);
        // `Modifier.weight(1f)` in a `Row { }`: the scope's extension on `Modifier`, which
        // kotlinc picks before a project's `Modifier.weight`
        if t.as_ref().is_none_or(|t| t.lib() == Some("Modifier"))
            && self.in_modifier_scope(f, i, name)
        {
            return Res::None;
        }
        if let Some(t) = &t {
            let v = self.member_of(t, name, args);
            if !v.is_empty() {
                return Res::Decls(v);
            }
            let v = self.extensions(f, name, Some(t), args, f.start(i));
            if !v.is_empty() {
                return Res::Decls(v);
            }
            // a smart cast to a subtype (`is Content -> state.items`): the one subtype that has
            // the member, else the one the nearest `is` before names
            if let Ty::Decl(r) = t
                && let Some((g, gi)) = self.decl(r)
            {
                let mut subs: Vec<(String, Vec<DeclRef>)> = Vec::new();
                for h in self.index.implementations(&g.syms.decls[gi].name) {
                    let sub = (h.path.clone(), h.offset);
                    if self.hierarchy_up(&Ty::Decl(sub.clone())).contains(t)
                        && let Some((sf, si)) = self.decl(&sub)
                    {
                        let mut m = self.member_of(&Ty::Decl(sub), name, args);
                        // Java has no smart casts: a Kotlin property reached by its accessor
                        // name is not a subtype's, whatever the value may be
                        let by_accessor = f.java
                            && m.iter().any(|r| {
                                self.decl(r).is_some_and(|(g, gi)| {
                                    !g.java
                                        && g.syms.decls[gi].kind == Kind::Property
                                        && g.syms.decls[gi].name != name
                                })
                            });
                        if !m.is_empty() && !by_accessor {
                            m.sort();
                            subs.push((sf.syms.decls[si].name.clone(), m));
                        }
                    }
                }
                let chosen = if subs.len() == 1 {
                    subs.pop()
                } else {
                    let names: Vec<&str> = subs.iter().map(|(n, _)| n.as_str()).collect();
                    let k = f.smart_cast_before(start, dot, &names);
                    k.and_then(|k| subs.into_iter().find(|(n, _)| *n == f.name(k)))
                };
                if let Some((_, found)) = chosen {
                    return Res::Decls(found);
                }
            }
            if let Some(class) = t.lib().filter(|l| *l != "Any") {
                return Res::Lib(self.lib_call(f, i, class, name));
            }
            // a project class without that member: inherited from its library supertype
            if matches!(t, Ty::Decl(_))
                && !any_receiver_scope_fn(name)
                && let Some(call) = self.inherited_lib_call(f, i, t, name)
            {
                return Res::Lib(call);
            }
            if matches!(t, Ty::Decl(_)) || t.lib().is_some_and(|l| l != "Any") {
                return Res::None;
            }
        }
        // the receiver's type is not known: an extension visible here, else the one member of
        // that name whose class this file names (a library call may share the name of the
        // project's only member of that name: that alone is no use of it)
        let ext = self.extensions(f, name, None, args, f.start(i));
        let mut members: Vec<(DeclRef, Decl)> = self
            .index
            .named(name)
            .filter(|(p, _, d)| d.container.is_some() && !d.kind.is_type() && visible(f, p, d))
            .map(|(p, _, d)| ((p.clone(), d.offset), d.clone()))
            .filter(|(r, _)| !ext.contains(r))
            .collect();
        members.retain(|(r, _)| {
            self.decl(r)
                .is_some_and(|(g, gi)| g.receiver_text(&g.syms.decls[gi]).is_none())
        });
        let members = pick(members, args).unwrap_or_default();
        if members.is_empty() && !ext.is_empty() {
            return Res::Decls(ext);
        }
        if members.is_empty() && args.is_none() && !f.java {
            let v = self.accessors_named_in(f, name);
            if !v.is_empty() {
                return Res::Decls(v);
            }
        }
        let named: Vec<DeclRef> = members
            .into_iter()
            .filter(|r| {
                self.decl(r).is_some_and(|(g, gi)| {
                    g.syms.decls[gi]
                        .container
                        .as_ref()
                        .is_some_and(|c| has_word(&f.text, c))
                })
            })
            .collect();
        if named.len() == 1 {
            Res::Decls(named)
        } else {
            Res::None
        }
    }

    /// The type of the receiver before the name at `at` (for debugging).
    #[cfg(test)]
    pub fn debug_receiver(&self, f: &FileInfo, at: usize) -> String {
        let Some(i) = f.tok_at(at) else {
            return "no token".into();
        };
        if i == 0 || f.t(i - 1) != "." {
            return "unqualified".into();
        }
        let mut e = i - 1;
        if e > 0 && f.t(e - 1) == "?" {
            e -= 1;
        }
        let s = f.expr_start(e);
        format!(
            "receiver `{}` : {:?}",
            &f.text[f.start(s)..f.end(e - 1)],
            self.type_of_expr(f, s, e)
        )
    }

    /// Whether the declaration `r` is `target` or overrides it.
    pub fn means(&self, r: &DeclRef, target: &DeclRef) -> bool {
        // what `r` overrides, along every supertype (`class C : A, B` overrides both)
        let mut todo = vec![r.clone()];
        let mut seen = HashSet::new();
        while let Some(cur) = todo.pop() {
            if cur == *target {
                return true;
            }
            if !seen.insert(cur.clone()) || seen.len() > 64 {
                continue;
            }
            let Some((f, i)) = self.decl(&cur) else {
                continue;
            };
            let d = &f.syms.decls[i];
            if !d.has_modifier("override") && !f.java {
                continue;
            }
            let Some(c) = f.classes_at(d.offset).first().copied().or_else(|| {
                f.syms.decls.iter().position(|x| {
                    x.kind.is_type() && Some(x.name.as_str()) == d.container.as_deref()
                })
            }) else {
                continue;
            };
            let class = (f.path.clone(), f.syms.decls[c].offset);
            let args = (d.kind == Kind::Fun).then(|| Args {
                count: d.params.len(),
                ..Default::default()
            });
            // the nearest member of that name up each direct supertype
            for s in self.supertypes(&class) {
                let up = self.hierarchy_up(&s).into_iter().find_map(|t| match t {
                    Ty::Decl(s) => {
                        let v: Vec<DeclRef> = self
                            .members(&s)
                            .into_iter()
                            .filter(|(_, m)| {
                                m.name == d.name
                                    && !m.kind.is_type()
                                    && args.as_ref().is_none_or(|a| fits(m, a))
                            })
                            .map(|(r, _)| r)
                            .collect();
                        (!v.is_empty()).then_some(v)
                    }
                    _ => None,
                });
                todo.extend(up.into_iter().flatten());
            }
        }
        false
    }

    /// Places in `files` where the declaration `target` is used (not the declaration itself).
    #[cfg(test)]
    pub fn usages(
        &self,
        target: &DeclRef,
        files: &[PathBuf],
        stop: &dyn Fn() -> bool,
    ) -> Vec<(PathBuf, usize)> {
        let mut out = Vec::new();
        for p in files {
            if stop() {
                break;
            }
            let Some(text) = self.texts.read(p) else {
                continue;
            };
            for (_, at) in self.usages_in(std::slice::from_ref(target), p, &text) {
                out.push((p.clone(), at));
            }
        }
        out
    }

    /// The names each of `targets` is spelled with (none for one not found): its own name, and
    /// for a Java getter or setter the Kotlin property name (`setFoo`: `foo`), for a Kotlin
    /// property its Java accessor names (`foo`: `getFoo`, `setFoo`).
    pub fn names_of(&self, targets: &[DeclRef]) -> Vec<Vec<String>> {
        targets
            .iter()
            .map(|t| {
                let Some((f, i)) = self.decl(t) else {
                    return self.local_at(t).into_iter().collect();
                };
                let mut v = vec![f.syms.decls[i].name.clone()];
                if let Some((p, role)) = self.java_property(&f, i) {
                    v.push(p.clone());
                    // a setter is every property its getters give: `is…` as well
                    if role == Role::Set {
                        let alt = format!("is{}", &f.syms.decls[i].name[3..]);
                        if alt != p && self.java_property_for(&f, i, Some(&alt)).is_some() {
                            v.push(alt);
                        }
                    }
                }
                v.extend(self.kotlin_accessors(&f, i).into_iter().map(|(n, _)| n));
                v.dedup();
                v
            })
            .collect()
    }

    /// The uses of each of `targets` in file `p` whose text the caller read, as (index into
    /// `targets`, offset).
    #[cfg(test)]
    pub fn usages_in(&self, targets: &[DeclRef], p: &Path, text: &Arc<str>) -> Vec<(usize, usize)> {
        self.usages_with_access(targets, &self.names_of(targets), p, text, true)
            .into_iter()
            .map(|(ti, at, _)| (ti, at))
            .collect()
    }

    /// [`Resolver::resolve`] for Find usages: a name with no answer because a lambda whose
    /// receiver is not known is around it (`head { title("Hi") }`) is listed for the project
    /// declaration it would mean without that lambda: shown, never edited (Rename does not ask
    /// here). A jump has no answer there.
    fn use_in_any_lambda(&self, f: &FileInfo, at: usize) -> Res {
        self.c.met_unknown.set(false);
        let sure = self.resolve(f, at);
        if !matches!(sure, Res::None) || !self.c.met_unknown.get() {
            return sure;
        }
        let switch = |on| {
            self.c.any_lambda.set(on);
            self.c.lambdas.swap(&self.c.any_lambdas);
        };
        switch(true);
        let r = self.resolve(f, at);
        switch(false);
        r
    }

    /// [`Resolver::usages_in`] with how each use touches a property or accessor target (read,
    /// write or both; `None` for other targets), and with `kdoc` the KDoc links to them.
    pub fn usages_with_access(
        &self,
        targets: &[DeclRef],
        names: &[Vec<String>],
        p: &Path,
        text: &Arc<str>,
        kdoc: bool,
    ) -> Vec<(usize, usize, Option<Access>)> {
        let mut out = Vec::new();
        // the words of the text, once: a plain name is asked of that, not searched for in the
        // body; only a name with other characters (a backticked one) scans it
        let spelled = crate::words::words_of(text);
        let has = |n: &str| {
            if crate::words::is_word(n) {
                spelled.contains(n)
            } else {
                #[cfg(test)]
                BODY_PROBES.with(|c| c.set(c.get() + 1));
                text.contains(n)
            }
        };
        if !names.iter().flatten().any(|n| has(n)) {
            return out;
        }
        let f = self.file_from(p, text);
        let mut seen = HashSet::new();
        let wanted: HashSet<&str> = names
            .iter()
            .flatten()
            .filter(|n| has(n))
            .map(String::as_str)
            .collect();
        let mut ranges = f.name_ranges(&wanted);
        for name in names.iter().flatten() {
            if !seen.insert(name) {
                continue;
            }
            let places = ranges.remove(name.as_str()).unwrap_or_default();
            if places.is_empty() {
                continue;
            }
            // the targets with this name; for a parameter, also what it belongs to
            let mut read = false;
            let mut named = Vec::new();
            for (ti, t) in targets.iter().enumerate().filter(|(ti, _)| names[*ti].contains(name)) {
                let local = self.local_at(t).is_some();
                named.push((ti, t, local.then(|| self.param_owner(t)).flatten()));
                // (in another file a local can only be named at a call: other names are not read)
                read |= !local || t.0 == p;
            }
            for r in places {
                // a declaration (an override too) is not a use
                if f.syms.decls.iter().any(|d| d.offset == r.start)
                    || f.tok_at(r.start).is_some_and(|i| {
                        i > 0
                            && matches!(
                                f.t(i - 1),
                                "fun" | "val" | "var" | "class" | "object" | "interface"
                            )
                            && f.t(i + 1) != "."
                    })
                {
                    continue;
                }
                let res = if read { self.use_in_any_lambda(&f, r.start) } else { Res::None };
                let tok = f.tok_at(r.start);
                for (ti, t, owner) in &named {
                    let means = match (&res, owner) {
                        (Res::Local(at), _) => *at == t.1 && t.0 == p && r.start != t.1,
                        (_, Some(o)) => tok.is_some_and(|i| self.names_param_of(&f, i, o)),
                        (Res::Decls(v), None) => v.iter().any(|d| self.means(d, t)),
                        _ => false,
                    };
                    if means {
                        let access = tok.and_then(|i| self.access_of(&f, i, t));
                        out.push((*ti, r.start, access));
                    }
                }
            }
        }
        // `[name]` links in KDoc, where they resolve to a target: listed on their own
        for doc in f.kdocs.iter().filter(|_| kdoc) {
            let c = &f.text[doc.clone()];
            let mut owner = None;
            for link in kdoc_links(c) {
                if !link.iter().any(|(_, n)| wanted.contains(n)) {
                    continue;
                }
                let Some(di) = *owner.get_or_insert_with(|| f.documented(doc.end)) else {
                    break;
                };
                let names_of_link: Vec<&str> = link.iter().map(|(_, n)| *n).collect();
                let meant = self.kdoc_link(&f, di, &names_of_link);
                for ((at, n), meant) in link.iter().zip(&meant) {
                    for (ti, t) in targets.iter().enumerate().filter(|(ti, _)| names[*ti].iter().any(|x| x == n)) {
                        if meant.iter().any(|m| m == t || self.means(m, t)) {
                            out.push((ti, doc.start + at, Some(Access::Doc)));
                        }
                    }
                }
            }
        }
        // a try that missed a file is done again: it needs the files read so far
        if !self.texts.missed() {
            self.forget(256);
        }
        out
    }

    /// What each part of the KDoc link `parts` (`[a]`, `[A.b]`, `[pkg.A.b]`) in the comment on
    /// declaration `di` of `f` means, like Kotlin's KDoc: a whole qualified name first, else the
    /// first part from that declaration and each next one a member of the type before it.
    fn kdoc_link(&self, f: &FileInfo, di: usize, parts: &[&str]) -> Vec<Vec<DeclRef>> {
        let types = |v: Vec<DeclRef>| -> Vec<DeclRef> {
            v.into_iter().filter(|r| self.decl(r).is_some_and(|(g, i)| g.syms.decls[i].kind.is_type())).collect()
        };
        // what the file may name by its qualified name: it and every class around it visible
        // (not a member of a private class of another file)
        let by_fqn = |q: &str| -> Vec<DeclRef> {
            self.by_fqn(q)
                .into_iter()
                .filter(|r| {
                    self.decl(r).is_some_and(|(g, i)| {
                        let d = &g.syms.decls[i];
                        visible(f, &r.0, d) && g.classes_at(d.offset).iter().all(|&c| visible(f, &r.0, &g.syms.decls[c]))
                    })
                })
                .collect()
        };
        let last = parts.len() - 1;
        let mut out = vec![Vec::new(); parts.len()];
        if last > 0 {
            let whole = by_fqn(&parts.join("."));
            if !whole.is_empty() {
                for (k, o) in out.iter_mut().enumerate().take(last) {
                    *o = types(by_fqn(&parts[..=k].join(".")));
                }
                out[last] = whole;
                return out;
            }
        }
        let mut cur = self.kdoc_name(f, di, parts[0]);
        for (k, part) in parts.iter().enumerate().skip(1) {
            out[k - 1] = types(cur);
            cur = out[k - 1].iter().flat_map(|c| self.kdoc_member(c, part).unwrap_or_default()).collect();
        }
        out[last] = cur;
        out
    }

    /// What the plain name `n` in the KDoc of declaration `di` means: a parameter of it, itself,
    /// a member of it (a class) or of a class around it, then a top-level declaration the file
    /// sees. Nothing for a type parameter, or where a library supertype may have that member.
    fn kdoc_name(&self, f: &FileInfo, di: usize, n: &str) -> Vec<DeclRef> {
        let d = &f.syms.decls[di];
        if let Some(p) = d.params.iter().find(|p| p.name == n) {
            return vec![(f.path.clone(), p.offset as usize)];
        }
        if f.type_params(d).iter().any(|(t, _)| t == n) {
            return Vec::new();
        }
        if d.name == n {
            return vec![(f.path.clone(), d.offset)];
        }
        // the members of an extension's receiver may come first: unsure, so nothing
        if !d.kind.is_type() && f.receiver_text(d).is_some() {
            return Vec::new();
        }
        let own = d.kind.is_type().then_some(di);
        for c in own.into_iter().chain(f.classes_at(d.offset)) {
            match self.kdoc_member(&(f.path.clone(), f.syms.decls[c].offset), n) {
                Some(v) if v.is_empty() => {}
                Some(v) => return v,
                None => return Vec::new(),
            }
        }
        let mut v = self.top_level(f, n, false);
        v.extend(self.top_level(f, n, true));
        v.sort();
        v.dedup();
        v
    }

    /// The members named `n` of project class `class`: the members of the class and the classes
    /// above it (the nearest that has one; a private one of a class above is not inherited),
    /// then their companions' (not an interface's above it). `None` when a supertype that is not
    /// a project class (or not found) may have it.
    fn kdoc_member(&self, class: &DeclRef, n: &str) -> Option<Vec<DeclRef>> {
        let mut unknown = false;
        let mut classes = Vec::new();
        for (k, t) in self.hierarchy_up(&Ty::Decl(class.clone())).into_iter().enumerate() {
            let c = match t {
                Ty::Decl(c) => c,
                Ty::Lib(l, _) if l == "Any" => continue,
                _ => {
                    unknown = true;
                    continue;
                }
            };
            let declared = self.decl(&c).map_or(0, |(g, i)| g.syms.decls[i].supers.len());
            unknown |= self.supertypes(&c).len() < declared;
            classes.push((k, c));
        }
        let named = |s: &DeclRef, k: usize| -> Vec<DeclRef> {
            self.members(s)
                .into_iter()
                .filter(|(_, m)| m.name == n && (k == 0 || !m.has_modifier("private")))
                .map(|(r, _)| r)
                .collect()
        };
        // the members of `this`, inherited ones too, come before any companion
        for (k, c) in &classes {
            let v = named(c, *k);
            if !v.is_empty() {
                return Some(v);
            }
        }
        if unknown {
            return None;
        }
        for (k, c) in &classes {
            let interface = self.decl(c).is_some_and(|(g, i)| g.syms.decls[i].kind == Kind::Interface);
            if *k > 0 && interface {
                continue;
            }
            if let Some(comp) = self.companion(c) {
                let v = named(&comp, *k);
                if !v.is_empty() {
                    return Some(v);
                }
            }
        }
        Some(Vec::new())
    }

    /// What every name in the file between bytes `from` and `to` means: `(start, end,
    /// meaning)` for the ones that are project declarations, locals or library members.
    pub fn refs_between(&self, p: &Path, from: usize, to: usize, chains: &mut Vec<(usize, LibCall)>) -> Vec<(usize, usize, Res)> {
        let Some(f) = self.file(p) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let first = f.toks.partition_point(|t| t.range.start < from);
        for (i, t) in f.toks.iter().enumerate().skip(first) {
            if t.range.start >= to {
                break;
            }
            if !f.ident(i) {
                continue;
            }
            let earlier = self.resolve_tok(&f, i);
            if let Some(call) = self.goto_chain(&f, i, &earlier) {
                chains.push((t.range.start, call));
            }
            match earlier {
                Res::None => {}
                r => out.push((t.range.start, t.range.end, r)),
            }
        }
        out
    }

    /// Drops what was read of `p` (its text changed).
    pub fn changed(&self, p: &Path) {
        self.c.files.borrow_mut().remove(p);
        self.c.types.borrow_mut().retain(|(q, _), _| q != p);
    }

    /// The simple type name of parameter `i` of a declaration (`Lazy<Repo>` is `Repo`).
    pub fn param_type(&self, d: &DeclRef, i: usize) -> Option<String> {
        let (f, di) = self.decl(d)?;
        let t = f.syms.decls[di]
            .params
            .get(i)?
            .ty
            .trim()
            .trim_end_matches('?')
            .to_string();
        let t = ["Lazy<", "Provider<"]
            .iter()
            .find_map(|w| {
                t.strip_prefix(w)
                    .and_then(|x| x.strip_suffix('>'))
                    .map(str::to_string)
            })
            .unwrap_or(t);
        Some(crate::index::type_name(&t))
    }

    /// The name and the 1-based line of a declaration, for showing it.
    pub fn describe(&self, r: &DeclRef) -> Option<(String, String)> {
        let (f, i) = self.decl(r)?;
        Some((
            f.syms.decls[i].name.clone(),
            crate::index::describe(&f.syms, &f.syms.decls[i]),
        ))
    }
}

impl FileInfo {
    /// The modifiers and accessor annotations before the property name at byte `at`
    /// (`@get:JvmName("n") private var x`), read back from its `val` / `var`.
    fn lead(&self, at: usize) -> Lead {
        let mut l = Lead::default();
        let Some(i) = self.tok_at(at) else { return l };
        if i == 0 || !matches!(self.t(i - 1), "val" | "var") {
            return l;
        }
        let mut k = i - 1;
        while k > 0 {
            k -= 1;
            let t = self.t(k);
            if t == ")" {
                let Some(open) = self.pair(k) else { break };
                if open >= 3 && self.t(open - 1) == "JvmName" && self.t(open - 2) == ":" {
                    let name = self.t(open + 1).trim_matches('"').to_string();
                    match self.t(open - 3) {
                        "@get" => l.get = Some(name),
                        "@set" => l.set = Some(name),
                        _ => {}
                    }
                    k = open - 3;
                } else if open > 0 {
                    // an annotation's arguments: on to its name
                    k = open;
                } else {
                    break;
                }
                continue;
            }
            match t {
                "private" => l.private = true,
                "const" | "@JvmField" => l.field = true,
                _ if self.kind(k) == Some(Tok::Annotation) => {}
                // `@get:Rule`: the name after the use-site target
                _ if k >= 2
                    && self.t(k - 1) == ":"
                    && self.kind(k - 2) == Some(Tok::Annotation) =>
                {
                    k -= 2;
                }
                "public" | "protected" | "internal" | "override" | "open" | "final"
                | "abstract" | "lateinit" | "actual" | "expect" | "external" => {}
                _ => break,
            }
        }
        l
    }

    /// `private` or `protected` when the property declared at byte `at` has a `private set` or
    /// `protected set` after it (before the next declaration).
    fn setter_narrowed(&self, at: usize) -> Option<&'static str> {
        let i = self.tok_at(at)?;
        let mut k = i + 1;
        while k < self.toks.len() {
            match self.t(k) {
                "(" | "{" | "[" => match self.pair(k) {
                    Some(close) => k = close,
                    None => break,
                },
                // an unmatched closer ends the class or the constructor
                ")" | "]" | "}" => break,
                "val" | "var" | "fun" | "class" | "interface" | "object" | "init"
                | "constructor" => break,
                "private" if self.t(k + 1) == "set" => return Some("private"),
                "protected" if self.t(k + 1) == "set" => return Some("protected"),
                _ => {}
            }
            k += 1;
        }
        None
    }

    /// Whether the name token `i` (not a member access) is an import alias of a declaration
    /// named `method`.
    fn imported_as(&self, i: usize, method: &str) -> bool {
        (i == 0 || self.t(i - 1) != ".")
            && self.imports.named.get(self.name(i)).is_some_and(|v| {
                v.iter()
                    .any(|q| q.rsplit('.').next().is_some_and(|last| last == method))
            })
    }

    /// Whether the name token `i` reaches the Java method `method` through Kotlin's property
    /// spelling: another name (`x.foo` for `getFoo`), or its own name (an `isFoo` getter) used
    /// neither as a call (`(`, `<`, a trailing `{`) nor as a reference (`::isFoo`).
    fn property_spelling(&self, i: usize, method: &str) -> bool {
        if self.java || self.in_import(i) {
            return false;
        }
        if self.name(i) != method {
            // an import alias of that very method (`import a.Flags.setFlag as flag`) is the
            // method, whatever it is spelled like
            return !self.imported_as(i, method);
        }
        let call = matches!(self.t(i + 1), "(" | "<")
            || self.t(i + 1) == "{" && !self.newline_before(i + 1);
        let reference = i > 1 && self.t(i - 1) == ":" && self.t(i - 2) == ":";
        !call && !reference
    }

    /// How the name token `i` is used as a property, from the code around it: `x.foo = v` and
    /// `x?.foo = v` write, `x.foo += 1`, `x.foo++` and `++x.foo` read and write, `Type::foo`
    /// may do both, anything else (`x.foo == v`, `::foo`, an argument) reads.
    fn access_at(&self, i: usize) -> Access {
        let glued = |a: usize, b: usize| b < self.toks.len() && self.end(a) == self.start(b);
        if i > 1 && self.t(i - 1) == ":" && self.t(i - 2) == ":" {
            let typed =
                i > 2 && self.ident(i - 3) && self.name(i - 3).starts_with(char::is_uppercase);
            return if typed { Access::Both } else { Access::Read };
        }
        let (n1, n2) = (self.t(i + 1), self.t(i + 2));
        if n1 == "=" && n2 != "=" {
            return Access::Write;
        }
        if matches!(n1, "+" | "-" | "*" | "/" | "%")
            && n2 == "="
            && glued(i + 1, i + 2)
            && self.t(i + 3) != "="
        {
            return Access::Both;
        }
        if matches!(n1, "+" | "-") && n2 == n1 && glued(i + 1, i + 2) {
            return Access::Both;
        }
        // `++x.foo`, `++a.b().foo`: before the receiver
        let k = match i.checked_sub(1).filter(|&d| self.t(d) == ".") {
            Some(d) if d > 0 && self.t(d - 1) == "?" => self.expr_start(d - 1),
            Some(d) => self.expr_start(d),
            None => i,
        };
        if k >= 2
            && matches!(self.t(k - 1), "+" | "-")
            && self.t(k - 2) == self.t(k - 1)
            && glued(k - 2, k - 1)
        {
            return Access::Both;
        }
        Access::Read
    }

    /// The name token of the nearest `x is Name` (or `is Name ->` branch of a `when`) before the
    /// receiver at tokens `start..dot`, inside the same function, whose name is one of `names`.
    fn smart_cast_before(&self, start: usize, dot: usize, names: &[&str]) -> Option<usize> {
        let at = self.start(start);
        let from = self
            .fun_at(at)
            .and_then(|fi| self.syms.decls[fi].body.as_ref())
            .map_or(0, |b| {
                self.toks.partition_point(|t| t.range.start < b.start)
            });
        let recv = &self.text[self.start(start)..self.end(dot - 1)];
        (from..start).rev().find_map(|k| {
            if self.t(k) != "is" || !names.contains(&self.name(k + 1)) {
                return None;
            }
            // `if (recv is Name) …` / `recv is Name && …`, with the receiver in what it guards
            let s = self.expr_start(k);
            let subject = s < k
                && &self.text[self.start(s)..self.end(k - 1)] == recv
                && (from..s)
                    .rev()
                    .find(|&o| self.t(o) == "(" && self.pair(o).is_some_and(|c| c > k))
                    .is_some_and(|o| {
                        let c = self.pair(o).unwrap_or(o);
                        if start < c {
                            return true;
                        }
                        if o == 0 || !matches!(self.t(o - 1), "if" | "while") {
                            return false;
                        }
                        let end = match self.t(c + 1) {
                            "{" => self.pair(c + 1).unwrap_or(c + 1),
                            _ => self.expr_end(c + 1, self.toks.len()),
                        };
                        start < end
                    });
            // a `when (recv)` branch `is Name ->` the receiver is in
            let branch = (self.newline_before(k) || matches!(self.t(k - 1), "{" | "," | ";"))
                && self.block_around(k).is_some_and(|(o, c)| {
                    o > 0
                        && c > start
                        && self.t(o - 1) == ")"
                        && self.is_when_block(o)
                        && self.pair(o - 1).is_some_and(|p| {
                            self.text[self.end(p)..self.start(o - 1)].trim() == recv
                        })
                });
            (subject || branch).then_some(k + 1)
        })
    }

    /// First token of the receiver expression that ends right before token `dot` (a `.`, `?.`
    /// or `::`): `a.b(c)[0]!!` of `a.b(c)[0]!!.name`.
    fn expr_start(&self, dot: usize) -> usize {
        self.receiver_start(dot, false)
    }

    fn receiver_start(&self, dot: usize, chain: bool) -> usize {
        let mut k = dot;
        loop {
            if k == 0 {
                return 0;
            }
            let p = k - 1;
            match self.t(p) {
                ")" | "]" | "}" => match self.pair(p) {
                    Some(o) => {
                        k = o;
                        // a call or index: take its callee too
                        if o > 0
                            && (self.ident(o - 1) || matches!(self.t(o - 1), ">" | ")" | "]"))
                            && self.t(p) != "}"
                            && (!chain || self.java || !self.newline_before(o))
                        {
                            continue;
                        }
                        if self.t(p) == "}" && o > 0 && (self.ident(o - 1) || self.t(o - 1) == ")")
                        {
                            continue;
                        }
                        // `(expr)`
                        if o == 0 || !matches!(self.t(o - 1), "." | "?") {
                            return o;
                        }
                    }
                    None => return k,
                },
                "!" | "?" => k = p,
                "." => k = p,
                ">" => {
                    // `foo<T>(…)`
                    let mut q = p;
                    let mut depth = 0;
                    while q > 0 {
                        match self.t(q) {
                            ">" => depth += 1,
                            "<" => {
                                depth -= 1;
                                if depth == 0 {
                                    break;
                                }
                            }
                            "(" | ")" | "{" | "}" | "=" | ";" => return k,
                            _ => {}
                        }
                        q -= 1;
                    }
                    k = q;
                }
                _ if self.ident(p)
                    || matches!(self.t(p), "this" | "super")
                    || matches!(self.kind(p), Some(Tok::Str | Tok::Num)) =>
                {
                    let p = self.string_pair(p).filter(|&o| o < p).unwrap_or(p);
                    k = p;
                    if p == 0 || !matches!(self.t(p - 1), "." | "?") {
                        if p > 0 && self.t(p - 1) == "." {
                            continue;
                        }
                        // `?.` is two tokens: keep going over `x?`
                        if p > 1 && self.t(p - 1) == "?" && self.t(p - 2) != "?" {
                            return p;
                        }
                        return p;
                    }
                }
                _ => return k,
            }
        }
    }
}

struct DepthGuard<'a>(&'a RefCell<usize>);

impl Drop for DepthGuard<'_> {
    fn drop(&mut self) {
        *self.0.borrow_mut() -= 1;
    }
}

/// The candidates that fit the call: by arguments when called, else any. `None` when there are
/// none at all (so a lookup goes on to the next scope).
/// Whether code in `f` sees the declaration `d` of file `p`: a `private` one only in its own
/// file, an `internal` one only in its own module (the folder that holds `src`).
fn visible(f: &FileInfo, p: &Path, d: &Decl) -> bool {
    if p == f.path {
        return true;
    }
    if d.has_modifier("private") {
        return false;
    }
    fn module(p: &Path) -> Option<&Path> {
        p.ancestors()
            .find(|a| a.ends_with("src"))
            .and_then(Path::parent)
    }
    !d.has_modifier("internal")
        || match (module(p), module(&f.path)) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        }
}

/// Whether two spellings of one generic class have the same type arguments (`List<String>` and
/// `List<Integer>` have not). A raw one, a wildcard or a type variable fits any: not known here.
fn same_type_args(a: &str, b: &str) -> bool {
    let args = |t: &str| -> Option<String> {
        let (_, rest) = t.split_once('<')?;
        let inner = rest.rsplit_once('>')?.0;
        Some(inner.split_whitespace().collect())
    };
    let open = |t: &str| {
        t.contains('?')
            || t.split(|c: char| !c.is_alphanumeric() && c != '_')
                .any(|w| w.len() == 1 && w.starts_with(char::is_uppercase))
    };
    match (args(a), args(b)) {
        (Some(x), Some(y)) => x == y || open(&x) || open(&y),
        _ => true,
    }
}

/// How a setter parameter fits a getter's type ([`Resolver::setter_fit`]).
#[derive(PartialEq, Eq)]
enum Fit {
    No,
    Same,
    Broader,
}

/// A word the lexer calls a keyword that Kotlin only reads as one in a modifier or declaration
/// position: after a `.` it is a member's name (`box.open`, `x.inner`).
fn soft_keyword(w: &str) -> bool {
    matches!(
        w,
        "value" | "data" | "get" | "set" | "field" | "by" | "out" | "open" | "inner" | "sealed"
            | "abstract" | "final" | "override" | "annotation" | "companion" | "const"
            | "crossinline" | "external" | "infix" | "inline" | "internal" | "lateinit"
            | "noinline" | "operator" | "private" | "protected" | "public" | "reified"
            | "suspend" | "tailrec" | "vararg" | "where" | "enum" | "actual" | "expect" | "init"
    )
}

/// A Java method's accessor role and Kotlin property name by its name and signature alone (a
/// setter's getter is not looked for): `getFoo()` not `void`, `isFoo()` boolean, `setFoo(x)`.
fn java_shape(d: &Decl) -> Option<(Role, String)> {
    if d.kind != Kind::Fun || d.has_modifier("static") || d.has_modifier("private") {
        return None;
    }
    let (role, prop) = java_role(&d.name)?;
    let ok = match role {
        Role::Get => d.params.is_empty() && !matches!(d.ty.trim(), "void" | ""),
        Role::Is => d.params.is_empty() && is_boolean(&d.ty),
        Role::Set => d.params.len() == 1,
    };
    ok.then_some((role, prop))
}

/// What stands before a Kotlin property's name ([`FileInfo::lead`]).
#[derive(Default)]
struct Lead {
    private: bool,
    /// `@JvmField` or `const`: Java reads the field, with no accessors.
    field: bool,
    /// `@get:JvmName("n")` / `@set:JvmName("n")`.
    get: Option<String>,
    set: Option<String>,
}

fn pick(found: Vec<(DeclRef, Decl)>, args: Option<&Args>) -> Option<Vec<DeclRef>> {
    if found.is_empty() {
        return None;
    }
    let fit: Vec<DeclRef> = match args {
        Some(a) => {
            let funs: Vec<&(DeclRef, Decl)> = found
                .iter()
                .filter(|(_, d)| d.kind == Kind::Fun || d.kind.is_type())
                .collect();
            let ok = plain_first(
                funs.iter().filter(|(_, d)| fits(d, a)).collect(),
                |(_, d)| d.params.iter().any(is_vararg),
            );
            let ok: Vec<DeclRef> = ok.into_iter().map(|(r, _)| r.clone()).collect();
            if !ok.is_empty() {
                ok
            } else if !funs.is_empty() && funs.len() == found.len() {
                funs.iter().map(|(r, _)| r.clone()).collect()
            } else {
                // a property of a function type (`val onClick: () -> Unit`)
                found
                    .iter()
                    .filter(|(_, d)| d.kind == Kind::Property)
                    .map(|(r, _)| r.clone())
                    .collect()
            }
        }
        None => {
            let props: Vec<DeclRef> = found
                .iter()
                .filter(|(_, d)| d.kind != Kind::Fun)
                .map(|(r, _)| r.clone())
                .collect();
            if props.is_empty() {
                found.into_iter().map(|(r, _)| r).collect()
            } else {
                props
            }
        }
    };
    (!fit.is_empty()).then_some(fit)
}

/// Element type of a collection, flow or holder (`List<T>`, `StateFlow<T>`, `Array<T>`).
fn elem(t: &Ty) -> Option<Ty> {
    match t {
        Ty::Lib(n, a) if n.ends_with("Map") => a.get(1).cloned().or_else(|| a.first().cloned()),
        Ty::Lib(_, a) => a.first().cloned(),
        _ => None,
    }
}

/// What iterating over a value of type `t` gives: a map's entries, else its elements.
fn iter_elem(t: &Ty) -> Option<Ty> {
    match t {
        Ty::Lib(n, a) if n.ends_with("Map") && a.len() == 2 => {
            Some(Ty::Lib("Entry".into(), a.clone()))
        }
        _ => elem(t),
    }
}

/// The type a library member returns, for the members code reads through most.
fn lib_member(t: &Ty, name: &str) -> Option<Ty> {
    let Ty::Lib(n, _) = t else { return None };
    if n == "Entry" {
        match name {
            "key" | "component1" => return t.arg(0),
            "value" | "component2" => return t.arg(1),
            _ => {}
        }
    }
    match name {
        "value"
        | "first"
        | "last"
        | "single"
        | "firstOrNull"
        | "lastOrNull"
        | "singleOrNull"
        | "get"
        | "getOrNull"
        | "getOrElse"
        | "elementAt"
        | "random"
        | "find"
        | "peek"
        | "getValue"
        | "awaitItem"
        | "expectMostRecentItem"
        | "await"
        | "getOrThrow"
        | "component1"
        | "requireValue"
        | "orThrow"
        | "unwrap" => elem(t),
        "orEmpty" | "toList" | "toMutableList" | "filter" | "filterNot" | "sortedBy" | "sorted"
        | "distinct" | "take" | "drop" | "asStateFlow" | "asFlow" | "asSharedFlow" | "reversed"
        | "filterNotNull" | "toSet" | "plus" | "minus" | "onEach" | "also" | "apply" => {
            Some(t.clone())
        }
        "data" if n == "Resource" => elem(t),
        _ => None,
    }
}

/// Splits `A, B<C, D>` at its top-level commas.
/// Where a lambda goes: the function called at token `callee`, and the parameter (by `name`
/// or `index`; neither for a trailing lambda, which takes the last one).
struct LambdaCall {
    callee: usize,
    name: Option<String>,
    index: Option<usize>,
    trailing: bool,
}

/// The call the lambda at `{` token `open` is passed to: `f(update = { … })`, `f(x, { … })`,
/// `f { … }`, `f(x) { … }`, `forEach loop@{ … }`.
fn lambda_call(f: &FileInfo, open: usize) -> Option<LambdaCall> {
    if open < 2 {
        return None;
    }
    let mut callee = open - 1;
    if f.t(callee) == "@" && callee > 1 {
        callee -= 2;
    }
    if matches!(f.t(callee), "=" | "(" | ",") {
        let mut name = None;
        if f.t(callee) == "=" && callee > 0 && f.ident(callee - 1) {
            name = Some(f.name(callee - 1).to_string());
        }
        let call_open = (0..open)
            .rev()
            .find(|&k| f.t(k) == "(" && f.pair(k).is_some_and(|c| c > open))?;
        let index = split_args_tokens(f, call_open)
            .iter()
            .position(|&(s, e)| s <= open && open < e)?;
        return Some(LambdaCall {
            callee: call_open.checked_sub(1)?,
            name,
            index: Some(index),
            trailing: false,
        });
    }
    if f.t(callee) == ")" {
        callee = f.pair(callee)?.checked_sub(1)?;
    }
    f.ident(callee).then_some(LambdaCall {
        callee,
        name: None,
        index: None,
        trailing: true,
    })
}

/// A library function that takes a trailing lambda, as far as resolution needs it.
struct KnownLambda {
    /// The lambda's receiver (`None`: none, or one whose members never hide the class's).
    receiver: Option<&'static str>,
    /// The lambda gets an `it`.
    it: bool,
}

/// Library calls with a trailing lambda that are common in Android code: the receiver their
/// lambda sees and whether it gets an `it`. Members of the receivers are in [`known_members`].
fn known_lambda_call(name: &str) -> Option<KnownLambda> {
    let (receiver, it) = match name {
        "buildString" => (Some("StringBuilder"), false),
        "buildList" => (Some("MutableList"), false),
        "buildSet" => (Some("MutableSet"), false),
        "buildMap" => (Some("MutableMap"), false),
        "buildAnnotatedString" => (Some("AnnotatedString.Builder"), false),
        "launch" | "async" | "coroutineScope" | "supervisorScope" | "runBlocking"
        | "withContext" | "withTimeout" | "withTimeoutOrNull" | "LaunchedEffect"
        | "repeatOnLifecycle" => (Some("CoroutineScope"), false),
        "runTest" => (Some("TestScope"), false),
        "channelFlow" | "callbackFlow" | "produce" => (Some("ProducerScope"), false),
        "flow" => (Some("FlowCollector"), false),
        "Column" => (Some("ColumnScope"), false),
        "Row" => (Some("RowScope"), false),
        "Box" => (Some("BoxScope"), false),
        "LazyColumn" | "LazyRow" => (Some("LazyListScope"), false),
        "DisposableEffect" => (Some("DisposableEffectScope"), false),
        // The Compose and Navigation lambdas below were read from the jars in the Gradle cache
        // (javap, and kotlinc 2.1.20 type-checking `val s: X = this` / `it` in each against
        // them, with a wrong receiver as the control):
        // material3-android 1.4.0 CardKt: `Card(…, content: ColumnScope.() -> Unit)`, the
        // same for ElevatedCard and OutlinedCard; ModalBottomSheetKt `ModalBottomSheet(…,
        // content: ColumnScope.() -> Unit)`. material-android 1.10.4 (Material 2) `Card(…,
        // content: () -> Unit)` has none: there only ColumnScope's members stay unresolved.
        "Card" | "ElevatedCard" | "OutlinedCard" | "ModalBottomSheet" => {
            (Some("ColumnScope"), false)
        }
        // material3-android 1.4.0 ButtonKt: `Button(onClick, …, content: RowScope.() -> Unit)`,
        // the same for TextButton, OutlinedButton, ElevatedButton and FilledTonalButton.
        "Button" | "TextButton" | "OutlinedButton" | "ElevatedButton" | "FilledTonalButton" => {
            (Some("RowScope"), false)
        }
        // animation-android 1.9.3 AnimatedVisibilityKt: `AnimatedVisibility(visible, …,
        // content: AnimatedVisibilityScope.() -> Unit)`.
        "AnimatedVisibility" => (Some("AnimatedVisibilityScope"), false),
        // animation-android 1.9.3 AnimatedContentKt: `AnimatedContent(targetState, …,
        // content: AnimatedContentScope.(targetState: S) -> Unit)`; navigation-compose-android
        // 2.9.7 NavGraphBuilderKt: `NavGraphBuilder.composable(route, …, content:
        // AnimatedContentScope.(NavBackStackEntry) -> Unit)`.
        "AnimatedContent" | "composable" => (Some("AnimatedContentScope"), true),
        // foundation-layout-android 1.9.3 BoxWithConstraintsKt: `BoxWithConstraints(…,
        // content: BoxWithConstraintsScope.() -> Unit)`.
        "BoxWithConstraints" => (Some("BoxWithConstraintsScope"), false),
        // navigation-compose-android 2.9.7 NavHostKt: `NavHost(navController,
        // startDestination, …, builder: NavGraphBuilder.() -> Unit)`.
        "NavHost" => (Some("NavGraphBuilder"), false),
        // foundation-android 1.9.3 LazyListScope / LazyDslKt: `item(key, contentType, content:
        // LazyItemScope.() -> Unit)`, `items(items: List<T>, …, itemContent:
        // LazyItemScope.(item: T) -> Unit)`, `items(count, …, itemContent:
        // LazyItemScope.(index: Int) -> Unit)`, `itemsIndexed(items, …, itemContent:
        // LazyItemScope.(index: Int, item: T) -> Unit)`. A grid's or a staggered grid's
        // `items` has a LazyGridItemScope / LazyStaggeredGridItemScope, whose members
        // (`animateItem`) LazyItemScope's include.
        "item" | "itemsIndexed" => (Some("LazyItemScope"), false),
        "items" => (Some("LazyItemScope"), true),
        // material3-android 1.4.0 `IconButton(onClick, …, content: () -> Unit)`,
        // `FloatingActionButton(onClick, …, content: () -> Unit)`; ui-android 1.9.2
        // AndroidDialog_androidKt `Dialog(onDismissRequest, properties, content: () -> Unit)`.
        "IconButton" | "FloatingActionButton" | "Dialog" => (None, false),
        // animation-android 1.9.3 CrossfadeKt: `Crossfade(targetState, …, content: (T) ->
        // Unit)`.
        "Crossfade" => (None, true),
        "remember"
        | "rememberSaveable"
        | "derivedStateOf"
        | "SideEffect"
        | "key"
        | "run"
        | "apply"
        | "with"
        | "synchronized"
        | "lazy"
        | "measureTimeMillis"
        | "measureNanoTime"
        | "measureTime"
        | "measureTimedValue"
        | "trace"
        | "traceAsync"
        | "Thread"
        | "Runnable"
        | "runCatching"
        | "setContent"
        | "thread"
        | "runOnUiThread"
        | "MaterialTheme"
        | "Surface"
        | "CompositionLocalProvider"
        | "require"
        | "check"
        | "requireNotNull"
        | "checkNotNull"
        | "assertThrows"
        | "assertFailsWith" => (None, false),
        "repeat" | "suspendCoroutine" | "suspendCancellableCoroutine" | "Scaffold" => (None, true),
        _ => return None,
    };
    Some(KnownLambda { receiver, it })
}

/// Library calls whose trailing lambda has no receiver (or none whose members could hide the
/// class's): the known ones, the scope functions and the common collection, flow, result and
/// view calls. A call in their lambda can be the class's. Any other library call's lambda may
/// have a receiver not known here (kotlinc picks its members first), so it stays unresolved.
fn no_receiver_lambda(name: &str) -> bool {
    known_lambda_call(name).is_some_and(|k| k.receiver.is_none())
        || any_receiver_scope_fn(name)
        || matches!(
            name,
            "forEach"
                | "forEachIndexed"
                | "map"
                | "mapIndexed"
                | "mapNotNull"
                | "mapTo"
                | "filter"
                | "filterIndexed"
                | "filterNot"
                | "first"
                | "firstOrNull"
                | "last"
                | "lastOrNull"
                | "single"
                | "singleOrNull"
                | "any"
                | "all"
                | "none"
                | "find"
                | "count"
                | "sortedBy"
                | "sortedByDescending"
                | "flatMap"
                | "associate"
                | "associateBy"
                | "associateWith"
                | "groupBy"
                | "sumOf"
                | "maxOf"
                | "minOf"
                | "maxByOrNull"
                | "minByOrNull"
                | "distinctBy"
                | "partition"
                | "indexOfFirst"
                | "indexOfLast"
                | "takeWhile"
                | "dropWhile"
                | "fold"
                | "reduce"
                | "joinToString"
                | "getOrPut"
                | "getOrElse"
                | "ifEmpty"
                | "ifBlank"
                | "removeIf"
                | "removeAll"
                | "retainAll"
                | "update"
                | "updateAndGet"
                | "getAndUpdate"
                | "collect"
                | "collectLatest"
                | "onEach"
                | "mapLatest"
                | "flatMapLatest"
                | "distinctUntilChangedBy"
                | "onSuccess"
                | "onFailure"
                | "mapCatching"
                | "recover"
                | "use"
                | "withLock"
                | "post"
                | "postDelayed"
                | "observe"
                | "setOnClickListener"
                | "setOnLongClickListener"
                | "addOnSuccessListener"
                | "addOnFailureListener"
                | "addOnCompleteListener"
                | "invokeOnCompletion"
                | "doOnTextChanged"
                | "doAfterTextChanged"
        )
}

/// Whether the name at token `i` stands where only a type can (`x: T`, `as T`, `is T`, `@T`,
/// `List<T>`), so no lambda receiver's member can be meant.
fn type_position(f: &FileInfo, i: usize) -> bool {
    if i == 0 {
        return false;
    }
    match f.t(i - 1) {
        ":" => !(i > 1 && f.t(i - 2) == ":"),
        "as" | "is" | "@" => true,
        "?" => i > 1 && f.t(i - 2) == "as",
        "<" | "," | "(" => type_args_around(f, i),
        // the result of a function type: `Map<K, (A) -> B>`
        ">" => i > 1 && f.arrow(i - 2) && type_args_around(f, i),
        _ => false,
    }
}

/// Whether token `i` is inside type arguments: back to an unmatched `<` after a name, which a
/// `>` closes (else it is a comparison: `foo(a < b, Item.CONST)`). Function types in them
/// (`(A) -> B`, `@Composable () -> Unit`, `suspend (A) -> B`) are types too.
fn type_args_around(f: &FileInfo, i: usize) -> bool {
    let mut depth = 0;
    let mut k = i;
    while k > 0 && i - k < TYPE_ARGS_SCAN {
        k -= 1;
        #[cfg(test)]
        TYPE_SCAN_STEPS.set(TYPE_SCAN_STEPS.get() + 1);
        match f.t(k) {
            ">" if k > 0 && f.arrow(k - 1) => k -= 1,
            ">" => depth += 1,
            "<" if depth == 0 => return k > 0 && f.ident(k - 1) && closes_type_args(f, k),
            "<" => depth -= 1,
            // a function type's parameters, before or around the name
            ")" => match f.pair(k) {
                Some(o) if f.arrow(k + 1) => k = o,
                _ => return false,
            },
            "(" if f.pair(k).is_some_and(|c| f.arrow(c + 1)) => {}
            "," | "." | "?" | "*" | "out" | "in" | "suspend" => {}
            _ if f.ident(k) || f.kind(k) == Some(Tok::Annotation) => {}
            _ => return false,
        }
    }
    false
}

/// How many tokens [`type_position`] reads back to the `<` of type arguments, and forward to
/// their `>`: a long list of call arguments is never read whole for each name in it.
const TYPE_ARGS_SCAN: usize = 64;

#[cfg(test)]
thread_local! {
    /// The tokens [`type_position`] read back on this thread (tests).
    static TYPE_SCAN_STEPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Whether the `<` at token `open` has a `>` closing it with only type tokens between, as
/// kotlinc reads type arguments. kotlinc 2.1.20 on
/// ```text
/// class Lib { val Item = Holder("Lib.Item.val") }
/// class Holder(val CONST: String)
/// class Item { companion object { const val CONST = "top.Item.CONST" } }
/// fun head(b: Lib.() -> String) = Lib().b()
/// fun foo(c: Boolean, s: String) = s
/// fun main() { val a = 1; val b = 2
///     println(head { foo(a < b, Item.CONST) }); println(head { foo(a<b, Item.CONST) }) }
/// ```
/// prints Lib.Item.val twice: no `>`, a comparison. On `foo2(a < b, c > d)` (four `Int` vals) it
/// reports "property access cannot have explicit type arguments": a `>` closing it makes
/// type arguments, spaces or not.
fn closes_type_args(f: &FileInfo, open: usize) -> bool {
    let mut depth = 0;
    let mut k = open + 1;
    while k < f.toks.len() && k - open < TYPE_ARGS_SCAN {
        match f.t(k) {
            "<" => depth += 1,
            ">" if depth == 0 => return true,
            ">" => depth -= 1,
            // a function type: `Map<K, (A) -> B>`, `@Composable () -> Unit`, `suspend (A) -> B`
            "(" => match f.pair(k) {
                Some(c) if f.arrow(c + 1) => k = c + 2,
                _ => return false,
            },
            "," | "." | "?" | "*" | "out" | "in" | "@" | "suspend" => {}
            _ if f.ident(k) || f.kind(k) == Some(Tok::Annotation) => {}
            _ => return false,
        }
        k += 1;
    }
    false
}

/// Library extensions on any `T` that take a lambda: called with no `x.` where there is an
/// implicit receiver, kotlinc picks them over a top-level project function of the same name.
fn any_receiver_scope_fn(name: &str) -> bool {
    matches!(
        name,
        "run" | "apply" | "let" | "also" | "takeIf" | "takeUnless" | "runCatching"
    )
}

/// The receivers in [`known_members`] whose members there are all extensions on `Modifier`
/// (javap on the jars at [`known_lambda_call`]: each takes a `Modifier` first, e.g. RowScope
/// `Modifier weight(Modifier, float, boolean)`, AnimatedVisibilityScope `Modifier
/// animateEnterExit(Modifier, EnterTransition, ExitTransition, String)`).
const MODIFIER_SCOPES: &[&str] = &[
    "ColumnScope",
    "RowScope",
    "BoxScope",
    "BoxWithConstraintsScope",
    "AnimatedVisibilityScope",
    "AnimatedContentScope",
    "LazyItemScope",
];

/// The members of a library receiver from [`known_lambda_call`] that a call in its lambda can
/// mean.
fn known_members(receiver: &str) -> Option<&'static [&'static str]> {
    const SCOPE: &[&str] = &[
        "launch",
        "async",
        "cancel",
        "coroutineContext",
        "isActive",
        "ensureActive",
    ];
    Some(match receiver {
        "StringBuilder" => &[
            "append",
            "appendLine",
            "insert",
            "delete",
            "deleteCharAt",
            "setLength",
            "setCharAt",
            "reverse",
            "replace",
            "clear",
        ],
        "MutableList" | "MutableSet" => &[
            "add",
            "addAll",
            "remove",
            "removeAt",
            "removeAll",
            "retainAll",
            "clear",
            "set",
            "get",
            "contains",
            "indexOf",
            "isEmpty",
        ],
        "MutableMap" => &[
            "put",
            "putAll",
            "remove",
            "get",
            "set",
            "clear",
            "containsKey",
            "getOrPut",
            "isEmpty",
        ],
        "AnnotatedString.Builder" => &[
            "append",
            "withStyle",
            "pushStyle",
            "pop",
            "addStyle",
            "toAnnotatedString",
        ],
        "CoroutineScope" => SCOPE,
        "TestScope" => &[
            "launch",
            "async",
            "cancel",
            "advanceUntilIdle",
            "advanceTimeBy",
            "runCurrent",
        ],
        "ProducerScope" => &[
            "launch",
            "async",
            "cancel",
            "send",
            "trySend",
            "close",
            "awaitClose",
        ],
        "FlowCollector" => &["emit", "emitAll"],
        "ColumnScope" => &["weight", "align", "alignBy"],
        "RowScope" => &["weight", "align", "alignBy", "alignByBaseline"],
        "BoxScope" => &["align", "matchParentSize"],
        "LazyListScope" => &["item", "items", "itemsIndexed", "stickyHeader"],
        "DisposableEffectScope" => &["onDispose"],
        // from the jars named at [`known_lambda_call`]: the interfaces' own members, with the
        // ones they inherit (AnimatedContentScope extends AnimatedVisibilityScope,
        // BoxWithConstraintsScope extends BoxScope)
        "AnimatedVisibilityScope" | "AnimatedContentScope" => &["animateEnterExit"],
        "BoxWithConstraintsScope" => &["align", "matchParentSize"],
        "LazyItemScope" => &[
            "fillParentMaxSize",
            "fillParentMaxWidth",
            "fillParentMaxHeight",
            "animateItem",
        ],
        // NavGraphBuilder and NavDestinationBuilder (navigation-common-android 2.9.7), and the
        // extensions on NavGraphBuilder in navigation-compose (`composable`, `dialog`,
        // `navigation`), navigation-common (`navigation`), navigation-runtime (`activity`) and
        // navigation-fragment (`fragment`, `dialog`) 2.9.7
        "NavGraphBuilder" => &[
            "destination",
            "unaryPlus",
            "addDestination",
            "build",
            "argument",
            "deepLink",
            "deepLinkSafeArgs",
            "action",
            "composable",
            "dialog",
            "navigation",
            "activity",
            "fragment",
        ],
        _ => return None,
    })
}

/// The properties of a library receiver from [`known_lambda_call`] that a bare name in its
/// lambda can mean, from the same jars: kotlinc picks them before the class's and top-level
/// ones.
fn known_properties(receiver: &str) -> &'static [&'static str] {
    match receiver {
        "AnimatedVisibilityScope" | "AnimatedContentScope" => &["transition"],
        "BoxWithConstraintsScope" => &[
            "constraints",
            "minWidth",
            "maxWidth",
            "minHeight",
            "maxHeight",
        ],
        "NavGraphBuilder" => &["provider", "id", "route", "label"],
        _ => &[],
    }
}

fn split_top(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let (mut depth, mut cur) = (0, String::new());
    for c in s.chars() {
        match c {
            '<' | '(' => depth += 1,
            '>' | ')' => depth -= 1,
            ',' if depth == 0 => {
                out.push(std::mem::take(&mut cur));
                continue;
            }
            _ => {}
        }
        cur.push(c);
    }
    if !cur.trim().is_empty() {
        out.push(cur);
    }
    out
}

/// Whether tokens `s..e` hold `==` or `!=` outside brackets (the lexer gives `=` `=`).
fn is_comparison(f: &FileInfo, s: usize, e: usize) -> bool {
    let mut k = s;
    while k + 1 < e {
        match f.t(k) {
            "(" | "[" | "{" => {
                k = f.pair(k).unwrap_or(k) + 1;
                continue;
            }
            "=" | "!" if f.t(k + 1) == "=" => return true,
            _ => {}
        }
        k = f.string_pair(k).filter(|&p| p > k).unwrap_or(k) + 1;
    }
    false
}

/// Types of the Kotlin standard library (and their Java twins Kotlin maps them to): a call on
/// them is a [`LibCall::builtin`], answered by the standard library, not a project declaration.
pub(crate) fn is_kotlin_type(t: &str) -> bool {
    matches!(
        t.split('<').next().unwrap_or(t),
        "Any" | "Unit" | "Nothing" | "String" | "CharSequence" | "Int" | "Long" | "Short"
            | "Byte" | "Double" | "Float" | "Boolean" | "Char" | "Number" | "Comparable"
            | "List" | "MutableList" | "ArrayList" | "Map" | "MutableMap" | "HashMap"
            | "LinkedHashMap" | "Set" | "MutableSet" | "HashSet" | "LinkedHashSet" | "Collection"
            | "MutableCollection" | "Iterable" | "MutableIterable" | "Iterator"
            | "MutableIterator" | "ListIterator" | "Sequence" | "Array" | "IntArray"
            | "LongArray" | "ByteArray" | "CharArray" | "ShortArray" | "FloatArray"
            | "DoubleArray" | "BooleanArray" | "Pair" | "Triple" | "Result" | "Lazy" | "Regex"
            | "IntRange" | "LongRange" | "CharRange" | "Enum" | "Throwable" | "Exception"
            | "Error" | "Function" | "KClass" | "StringBuilder"
    )
}

/// The Java class a Kotlin type is, when Kotlin keeps the Java class's members on it.
fn java_twin(t: &str) -> Option<&'static str> {
    Some(match t.split('<').next().unwrap_or(t) {
        "ArrayList" => "java.util.ArrayList",
        "HashMap" => "java.util.HashMap",
        "LinkedHashMap" => "java.util.LinkedHashMap",
        "HashSet" => "java.util.HashSet",
        "LinkedHashSet" => "java.util.LinkedHashSet",
        "StringBuilder" => "java.lang.StringBuilder",
        "Throwable" => "java.lang.Throwable",
        "Exception" => "java.lang.Exception",
        "Error" => "java.lang.Error",
        _ => return None,
    })
}

/// A whole-number literal (decimal, `0x…` or `0b…`) too big for an `Int`: kotlinc types it
/// `Long`. (A Java `-2147483648` is an `int`; read here without its minus, it counts as `Long`.)
fn past_int(l: &str) -> bool {
    let (digits, radix) = match l.get(..2) {
        Some("0x") => (&l[2..], 16),
        Some("0b") => (&l[2..], 2),
        _ => (l, 10),
    };
    let digits = digits.replace('_', "");
    u64::from_str_radix(&digits, radix).is_ok_and(|n| n > i32::MAX as u64)
        // past even u64 (which kotlinc rejects): not an Int either
        || radix == 10 && !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) && digits.len() > 19
}

/// The type of a number literal: `0f` Float, `0L` Long, `1.5` / `1e3` Double, else Int.
fn num_type(lit: &str, java: bool) -> &'static str {
    let l = lit.to_ascii_lowercase();
    let hex = l.starts_with("0x") || l.starts_with("0b");
    if !hex && l.ends_with('f') {
        "Float"
    // Java types a hex, octal or binary literal of 32 bits as `int` (0xFF000000 is a color);
    // only a decimal one past Int needs the `L`
    } else if l.ends_with('l') || past_int(&l) && !(java && (hex || l.starts_with('0'))) {
        "Long"
    } else if !hex && (l.contains('.') || l.contains('e') || l.ends_with('d')) {
        "Double"
    } else {
        "Int"
    }
}

/// Token ranges of the arguments of the call whose `(` is token `open`.
fn split_args_tokens(f: &FileInfo, open: usize) -> Vec<(usize, usize)> {
    let Some(close) = f.pair(open) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut s = open + 1;
    let mut k = open + 1;
    while k < close {
        match f.t(k) {
            "(" | "[" | "{" => {
                k = f.pair(k).unwrap_or(k) + 1;
                continue;
            }
            "," => {
                out.push((s, k));
                s = k + 1;
            }
            _ => {}
        }
        k = f.string_pair(k).filter(|&p| p > k).unwrap_or(k) + 1;
    }
    if s < close {
        out.push((s, close));
    }
    out
}

pub fn has_word(text: &str, w: &str) -> bool {
    text.match_indices(w).any(|(i, _)| {
        let ok = |c: Option<char>| !c.is_some_and(|c| c.is_alphanumeric() || c == '_');
        ok(text[..i].chars().next_back()) && ok(text[i + w.len()..].chars().next())
    })
}

// ---------------------------------------------------------------- Hilt / Dagger

/// What a file adds to the Hilt graph: bindings it provides and places it injects into.
#[derive(Clone, Debug, Default)]
pub struct HiltFile {
    pub providers: Vec<Binding>,
    pub sites: Vec<Site>,
    /// The names its keys depend on: the words of each key and the annotations read for it.
    names: HashSet<String>,
}

/// A `@Provides` / `@Binds` function or an `@Inject constructor` class, by the key it provides.
#[derive(Clone, Debug)]
pub struct Binding {
    pub decl: DeclRef,
    pub key: String,
}

/// A place a binding is injected: a constructor or `@Provides` / `@Binds` parameter, or an
/// `@Inject` field.
#[derive(Clone, Debug)]
pub struct Site {
    /// The class, function or field declaration.
    pub owner: DeclRef,
    /// Which parameter (`None` for a field); the accuracy test reads it.
    #[cfg_attr(not(test), allow(dead_code))]
    pub param: Option<usize>,
    /// Offset of the parameter's or field's name.
    pub at: usize,
    pub key: String,
}

/// Test code: test source sets and test-support modules (`*-test`, `ui-test`, `testing`: the
/// folder that holds `src`, so folders above the project do not count).
pub fn is_test_path(p: &Path) -> bool {
    let parts: Vec<String> = p
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    parts.windows(2).any(|w| {
        let (c, next) = (&w[0], &w[1]);
        c == "src" && next.to_lowercase().contains("test")
            || next == "src"
                && (c.ends_with("-test")
                    || c.starts_with("test-")
                    || c == "testing"
                    || c.ends_with("-testing"))
    })
}

/// Of declarations in test and in production code, the ones of `f`'s kind (test code sees its
/// own first, like Hilt; production code never sees test code when it has its own).
fn same_source_set_first(f: &FileInfo, v: &mut Vec<DeclRef>) {
    let test = is_test_path(&f.path);
    if v.iter().any(|r| is_test_path(&r.0) == test) {
        v.retain(|r| is_test_path(&r.0) == test);
    }
}

fn variant(p: &Path) -> String {
    crate::index::source_set(p)
}

impl Resolver<'_> {
    fn key_of(&self, t: &Ty) -> String {
        match t {
            // by fully qualified name, not place: a consumer's key stays right when only the
            // declaring file changes (an import added above it)
            Ty::Decl(r) => match self.decl(r) {
                Some((f, i)) => crate::index::qualified(&f.syms, &f.syms.decls[i]),
                None => format!("{}#{}", r.0.display(), r.1),
            },
            Ty::Lib(n, a) if a.is_empty() => n.clone(),
            Ty::Lib(n, a) => format!(
                "{n}<{}>",
                a.iter()
                    .map(|x| self.key_of(x))
                    .collect::<Vec<_>>()
                    .join(",")
            ),
            Ty::Any | Ty::All(_) => "*".into(),
        }
    }

    /// The binding key of a type written in `f`: `Lazy<T>` / `Provider<T>` are `T`, a map is
    /// keyed by its value type, annotations in type arguments are dropped.
    fn hilt_key(&self, f: &FileInfo, ty: &str, at: usize, qualifiers: &[String]) -> Option<String> {
        let mut clean = String::new();
        let mut skip = false;
        for w in
            ty.split_inclusive(|c: char| !(c.is_alphanumeric() || c == '_' || c == '@' || c == '.'))
        {
            if w.starts_with('@') {
                skip = true;
                continue;
            }
            if skip && w.trim().is_empty() {
                skip = false;
                continue;
            }
            skip = false;
            clean.push_str(w);
        }
        let t = self.type_text(f, &clean, at, &[])?;
        let t = unwrap_provider(t);
        let t = match t {
            Ty::Lib(n, a) if n.ends_with("Map") && a.len() == 2 => {
                Ty::Lib("Map".into(), vec![Ty::Any, unwrap_provider(a[1].clone())])
            }
            Ty::Lib(n, a) if n.ends_with("Set") => Ty::Lib("Set".into(), a),
            t => t,
        };
        let mut k = self.key_of(&t);
        for q in qualifiers {
            k.push_str(" @");
            k.push_str(q);
        }
        Some(k)
    }

    /// Qualifier annotations (`@Named("io")`, an annotation class marked `@Qualifier`) of the
    /// declaration or parameter whose name is token `i`, and the names of all its annotations.
    fn qualifiers_before(&self, f: &FileInfo, i: usize, param: bool) -> (Vec<String>, Vec<String>) {
        let (mut quals, mut all) = (Vec::new(), Vec::new());
        let mut k = i;
        if !param && !f.java {
            // back to `fun` / `val` / `var` / `class` over a receiver and type parameters
            while k > 0
                && i - k < 40
                && !matches!(
                    f.t(k),
                    "fun" | "val" | "var" | "class" | "object" | "interface"
                )
            {
                k -= 1;
            }
        }
        if f.java {
            // over the type: `Lazy<Foo> name`, `Map<K, V> name`; a comma outside `<…>` ends
            // the parameter before
            let mut depth = 0;
            while k > 0
                && (f.kind(k - 1) == Some(Tok::Ident)
                    || matches!(f.t(k - 1), "." | "<" | ">" | "[" | "]" | "?" | ","))
            {
                match f.t(k - 1) {
                    ">" => depth += 1,
                    "<" => depth -= 1,
                    "," if depth <= 0 => break,
                    _ => {}
                }
                k -= 1;
            }
        }
        while k > 0 {
            k -= 1;
            let w = f.t(k);
            let ann = if w == ")" {
                let Some(o) = f.pair(k) else { break };
                if o > 0
                    && (f.kind(o - 1) == Some(Tok::Annotation)
                        || f.ident(o - 1)
                            && o > 2
                            && f.t(o - 2) == ":"
                            && f.kind(o - 3) == Some(Tok::Annotation))
                {
                    Some((o - 1, Some(f.text[f.start(o)..f.end(k)].to_string())))
                } else {
                    break;
                }
            } else if f.kind(k) == Some(Tok::Annotation)
                || f.ident(k)
                    && k > 1
                    && f.t(k - 1) == ":"
                    && f.kind(k - 2) == Some(Tok::Annotation)
            {
                Some((k, None))
            } else if f.kind(k) == Some(Tok::Keyword)
                && !matches!(
                    w,
                    "fun" | "class" | "object" | "interface" | "this" | "return" | "else"
                )
            {
                continue;
            } else {
                break;
            };
            if let Some((n, arg)) = ann {
                let name = f.t(n).trim_start_matches('@');
                let name = name.rsplit('.').next().unwrap_or(name).to_string();
                // `@field:Named`: the target is the annotation token before the `:`
                k = if f.kind(n) != Some(Tok::Annotation) {
                    n - 2
                } else {
                    n
                };
                if matches!(
                    name.as_str(),
                    "field" | "param" | "set" | "get" | "property" | "setparam" | "receiver"
                ) {
                    continue;
                }
                let qualifier = name == "Named"
                    || self
                        .index
                        .named(&name)
                        .any(|(_, _, d)| d.kind.is_type() && d.has_annotation("Qualifier"));
                if qualifier {
                    quals.push(format!("{name}{}", qualifier_arg(&arg.unwrap_or_default())));
                }
                all.push(name);
            }
        }
        quals.sort();
        (quals, all)
    }

    /// What one file adds to the Hilt graph.
    pub fn hilt_file(&self, path: &Path) -> HiltFile {
        let mut out = HiltFile::default();
        let Some(f) = self.file(path) else { return out };
        for d in &f.syms.decls {
            let r = (f.path.clone(), d.offset);
            let Some(ti) = f.tok_at(d.offset) else {
                continue;
            };
            match d.kind {
                Kind::Fun if d.has_annotation("Provides") || d.has_annotation("Binds") => {
                    let (quals, all) = self.qualifiers_before(&f, ti, false);
                    let ty = match self.type_of_decl(&r) {
                        Some(t) => Some(t),
                        None => self.type_text(&f, &d.ty, d.offset, &f.type_params(d)),
                    };
                    let base = if d.ty.is_empty() {
                        ty.map(|t| self.key_of(&unwrap_provider(t)))
                    } else {
                        self.hilt_key(&f, &d.ty, d.offset, &[])
                    };
                    if let Some(mut key) = base {
                        if all.iter().any(|a| a == "IntoSet") {
                            key = format!("Set<{key}>");
                        } else if all.iter().any(|a| a == "IntoMap") {
                            key = format!("Map<*,{key}>");
                        }
                        for q in &quals {
                            key.push_str(" @");
                            key.push_str(q);
                        }
                        out.names.extend(key_words(&key).chain(all.iter().cloned()));
                        out.providers.push(Binding {
                            decl: r.clone(),
                            key,
                        });
                    }
                    for (pi, p) in d.params.iter().enumerate() {
                        self.add_site(&f, &mut out, &r, Some(pi), p.offset as usize, &p.ty);
                    }
                }
                _ if d.kind.is_type() => {
                    // the scanner reads `@AssistedInject constructor` off the tokens
                    let assisted = d.has_annotation("AssistedInject");
                    if d.has_annotation("Inject") || assisted {
                        if !assisted {
                            let key = self.key_of(&Ty::Decl(r.clone()));
                            out.names.extend(key_words(&key));
                            out.providers.push(Binding {
                                decl: r.clone(),
                                key,
                            });
                        }
                        for (pi, p) in d.params.iter().enumerate() {
                            let pt = f.tok_at(p.offset as usize).unwrap_or(0);
                            let (_, all) = self.qualifiers_before(&f, pt, true);
                            if all.iter().any(|a| a == "Assisted") {
                                continue;
                            }
                            self.add_site(&f, &mut out, &r, Some(pi), p.offset as usize, &p.ty);
                        }
                    }
                }
                Kind::Property if d.has_annotation("Inject") => {
                    self.add_site(&f, &mut out, &r, None, d.offset, &d.ty);
                }
                _ => {}
            }
        }
        out
    }

    fn add_site(
        &self,
        f: &FileInfo,
        out: &mut HiltFile,
        owner: &DeclRef,
        param: Option<usize>,
        at: usize,
        ty: &str,
    ) {
        let Some(ti) = f.tok_at(at) else { return };
        let (quals, all) = self.qualifiers_before(f, ti, param.is_some());
        // a type that does not resolve yet (its class may move into reach) by its words
        out.names.extend(all.into_iter().chain(key_words(ty)));
        if let Some(key) = self.hilt_key(f, ty, at, &quals) {
            out.names.extend(key_words(&key));
            out.sites.push(Site {
                owner: owner.clone(),
                param,
                at,
                key,
            });
        }
    }
}

/// A qualifier's arguments as Dagger compares them: `(value = "a")` is `("a")`, and spaces
/// outside strings do not count.
fn qualifier_arg(arg: &str) -> String {
    let (mut out, mut in_str, mut prev) = (String::new(), false, ' ');
    for c in arg.chars() {
        if c == '"' && prev != '\\' {
            in_str = !in_str;
        }
        if in_str || !c.is_whitespace() {
            out.push(c);
        }
        prev = c;
    }
    match out.strip_prefix("(value=") {
        Some(rest) => format!("({rest}"),
        None => out,
    }
}

/// The words of a binding key (`a.Repo @Named("x")`), for [`HiltFile::names`].
fn key_words(key: &str) -> impl Iterator<Item = String> + '_ {
    key.split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty())
        .map(str::to_string)
}

fn unwrap_provider(t: Ty) -> Ty {
    match t {
        Ty::Lib(n, a) if matches!(n.as_str(), "Lazy" | "Provider") && a.len() == 1 => a[0].clone(),
        t => t,
    }
}

/// A [`HiltGraph`]'s bindings and sites by key: a lookup reads only those of its key.
#[derive(Default)]
pub struct HiltKeys<'g> {
    providers: HashMap<&'g str, Vec<&'g Binding>>,
    sites: HashMap<&'g str, Vec<&'g Site>>,
}

impl<'g> HiltKeys<'g> {
    /// The providers a site gets: test code sees test modules, production code does not; a
    /// `release` source set gives way to the others.
    pub fn providers_of(&self, site: &Site) -> Vec<&'g Binding> {
        let test = is_test_path(&site.owner.0);
        let mut v: Vec<&Binding> = self
            .providers
            .get(site.key.as_str())
            .into_iter()
            .flatten()
            .copied()
            .filter(|b| test || !is_test_path(&b.decl.0))
            .collect();
        if test && v.iter().any(|b| is_test_path(&b.decl.0)) {
            v.retain(|b| is_test_path(&b.decl.0));
        }
        if v.iter().any(|b| variant(&b.decl.0) != "release") {
            v.retain(|b| variant(&b.decl.0) != "release");
        }
        v.sort_by(|a, b| a.decl.cmp(&b.decl));
        v
    }

    /// The sites that get this binding.
    pub fn injected_in(&self, b: &Binding) -> Vec<&'g Site> {
        let mut v: Vec<&Site> = self
            .sites
            .get(b.key.as_str())
            .into_iter()
            .flatten()
            .copied()
            .filter(|s| self.providers_of(s).iter().any(|p| p.decl == b.decl))
            .collect();
        v.sort_by(|a, b| (&a.owner, a.at).cmp(&(&b.owner, b.at)));
        v
    }
}

/// The project's Hilt graph from each file's part.
#[derive(Default)]
pub struct HiltGraph {
    pub files: HashMap<PathBuf, (u64, Rc<HiltFile>)>,
    /// The index generation the parts are up to date with, and the files still to read.
    at: Option<u64>,
    pending: Vec<PathBuf>,
    round: u64,
}

fn has_hilt(f: &FileSyms) -> bool {
    f.decls.iter().any(|d| {
        d.annotations
            .iter()
            .any(|a| matches!(&**a, "Provides" | "Binds" | "Inject" | "AssistedInject"))
    })
}

impl HiltGraph {
    /// The next files [`HiltGraph::refresh`] reads, to read them ahead.
    pub fn upcoming(&self, n: usize) -> impl Iterator<Item = &Path> {
        self.pending.iter().rev().take(n).map(PathBuf::as_path)
    }

    /// Brings the parts up to date: at first every file with Hilt annotations, later only the
    /// files changed since (bindings are keyed by qualified name, so a file whose declarations
    /// moved is all that is read again). Returns whether it finished (else `stop` cut it short;
    /// call again).
    pub fn refresh(&mut self, r: &Resolver, stop: &dyn Fn() -> bool) -> bool {
        // a build cut short before the index was replaced: its files belong to the old one
        if !self.pending.is_empty() && r.index.changed_since(self.round).is_none() {
            self.pending.clear();
            self.at = None;
        }
        if self.pending.is_empty() {
            let changed = self.at.and_then(|g| r.index.changed_since(g));
            self.round = r.index.generation;
            match changed {
                Some(c) => {
                    // types of the changed files: one that moved to another package or became
                    // a `@Qualifier` changes the keys of every file that names it
                    let mut types: HashSet<String> = HashSet::new();
                    for p in c {
                        let p = p.to_path_buf();
                        let f = r.index.files.get(&p);
                        types.extend(f.into_iter().flat_map(|f| {
                            f.decls
                                .iter()
                                .filter(|d| d.kind.is_type())
                                .map(|d| d.name.clone())
                        }));
                        match f {
                            Some(f) if has_hilt(f) => self.pending.push(p),
                            _ => {
                                self.files.remove(&p);
                            }
                        }
                    }
                    let queued: HashSet<PathBuf> = self.pending.iter().cloned().collect();
                    let again: Vec<PathBuf> = self
                        .files
                        .iter()
                        .filter(|(p, (_, part))| {
                            !queued.contains(*p) && part.names.iter().any(|n| types.contains(n))
                        })
                        .map(|(p, _)| p.clone())
                        .collect();
                    for p in again {
                        self.files.remove(&p);
                        self.pending.push(p);
                    }
                }
                None => {
                    self.pending = r
                        .index
                        .files
                        .iter()
                        .filter(|(_, f)| has_hilt(f))
                        .map(|(p, _)| p.clone())
                        .collect();
                    let keep: HashSet<&PathBuf> = self.pending.iter().collect();
                    self.files.retain(|p, _| keep.contains(p));
                }
            }
            if self.pending.is_empty() {
                self.at = Some(self.round);
                return true;
            }
        }
        // at least one file each call, so a short time budget still gets there
        let mut first = true;
        while let Some(p) = self.pending.pop() {
            if !first && stop() {
                self.pending.push(p);
                return false;
            }
            first = false;
            let text = match r.texts.read_or_miss(&p) {
                Ok(Some(t)) => t,
                Ok(None) => continue,
                // read ahead first, then again
                Err(()) => {
                    self.pending.push(p);
                    return false;
                }
            };
            let h = {
                use std::hash::{Hash, Hasher};
                let mut s = std::collections::hash_map::DefaultHasher::new();
                text.hash(&mut s);
                s.finish()
            };
            if self.files.get(&p).is_some_and(|(old, _)| *old == h) {
                continue;
            }
            // read again from this text, not from the disk a second time
            r.changed(&p);
            r.file_from(&p, &text);
            let part = r.hilt_file(&p);
            if r.texts.missed() {
                // its keys may name a type of a file not read yet
                r.texts.keep(&p, text);
                self.pending.push(p);
                return false;
            }
            self.files.insert(p, (h, Rc::new(part)));
            r.forget(512);
        }
        self.at = Some(self.round);
        true
    }

    fn providers(&self) -> impl Iterator<Item = &Binding> {
        self.files.values().flat_map(|(_, f)| f.providers.iter())
    }
    fn sites(&self) -> impl Iterator<Item = &Site> {
        self.files.values().flat_map(|(_, f)| f.sites.iter())
    }

    /// The bindings and sites by key, for many lookups in a row.
    pub fn keys(&self) -> HiltKeys<'_> {
        let mut k = HiltKeys::default();
        for b in self.providers() {
            k.providers.entry(&b.key).or_default().push(b);
        }
        for s in self.sites() {
            k.sites.entry(&s.key).or_default().push(s);
        }
        k
    }

    #[cfg(test)]
    pub fn providers_of(&self, site: &Site) -> Vec<&Binding> {
        self.keys().providers_of(site)
    }

    #[cfg(test)]
    pub fn injected_in(&self, b: &Binding) -> Vec<&Site> {
        self.keys().injected_in(b)
    }

    #[cfg(test)]
    pub fn binding(&self, d: &DeclRef) -> Option<&Binding> {
        self.providers().find(|b| b.decl == *d)
    }

    #[cfg(test)]
    pub fn sites_of(&self, owner: &DeclRef) -> Vec<&Site> {
        self.sites().filter(|s| s.owner == *owner).collect()
    }
}

/// The modifiers that may stand before a declaration's keyword.
const MODIFIERS: &[&str] = &[
    "public", "private", "protected", "internal", "open", "final", "abstract", "sealed", "data",
    "enum", "annotation", "inner", "override", "lateinit", "const", "inline", "suspend", "tailrec",
    "operator", "infix", "external", "expect", "actual", "value", "companion",
];

/// The `[name]` and `[a.b.Name]` links of KDoc comment `c`: each part's byte offset in `c` and
/// its text. Not links: `[text](url)`, the label of `[label][Name]`, `\[`, one in code (a run
/// of backticks to the next run of the same length: `` `a` ``, ``` ``a`` ```, a fenced block).
fn kdoc_links(c: &str) -> Vec<Vec<(usize, &str)>> {
    let b = c.as_bytes();
    let mut out = Vec::new();
    // the length of the backtick run that opened the code span the scan is in
    let mut code: Option<usize> = None;
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'`' {
            let run = b[i..].iter().take_while(|&&t| t == b'`').count();
            i += run;
            code = match code {
                None => Some(run),
                Some(open) if open == run => None,
                open => open,
            };
            continue;
        }
        let open = i;
        i += 1;
        if b[open] != b'[' || code.is_some() || open > 0 && b[open - 1] == b'\\' {
            continue;
        }
        let Some(len) = c[open + 1..].find(']') else {
            break;
        };
        let inner = &c[open + 1..open + 1 + len];
        if matches!(b.get(open + 2 + len), Some(b'(' | b'['))
            || !inner.split('.').all(crate::words::is_word)
        {
            continue;
        }
        let mut at = open + 1;
        out.push(
            inner
                .split('.')
                .map(|p| {
                    let part = (at, p);
                    at += p.len() + 1;
                    part
                })
                .collect(),
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An index of `files` (path, text) and a resolver over their texts.
    fn project(files: &[(&str, &str)]) -> (Index, Texts) {
        let mut index = Index::default();
        let mut open = HashMap::new();
        for (p, t) in files {
            index.update(Path::new(p), t);
            open.insert(PathBuf::from(p), Arc::from(*t));
        }
        (index, Texts::new(open))
    }

    /// What the `n`-th `name` (from 1) in file `path` resolves to, as `file:line` of each
    /// declaration ("local" for a local, "-" for none).
    fn at(r: &Resolver, path: &str, name: &str, n: usize) -> String {
        let f = r.file(Path::new(path)).unwrap();
        let o = crate::refactor::occurrences(&f.text, name)[n - 1].start;
        match r.resolve(&f, o) {
            Res::Decls(v) => v
                .iter()
                .map(|(p, off)| {
                    let t = r.texts.read(p).unwrap();
                    format!("{}:{}", p.display(), t[..*off].matches('\n').count() + 1)
                })
                .collect::<Vec<_>>()
                .join(" "),
            Res::Local(_) => "local".into(),
            // not a project declaration either (the library call is checked on its own)
            Res::Lib(_) | Res::None => "-".into(),
        }
    }

    fn usages_of(r: &Resolver, path: &str, name: &str, line: usize, files: &[&str]) -> Vec<String> {
        let f = r.file(Path::new(path)).unwrap();
        let d = f
            .syms
            .decls
            .iter()
            .find(|d| d.name == name && f.text[..d.offset].matches('\n').count() + 1 == line)
            .unwrap();
        let files: Vec<PathBuf> = files.iter().map(PathBuf::from).collect();
        r.usages(&(PathBuf::from(path), d.offset), &files, &|| false)
            .into_iter()
            .map(|(p, o)| {
                let t = r.texts.read(&p).unwrap();
                format!("{}:{}", p.display(), t[..o].matches('\n').count() + 1)
            })
            .collect()
    }

    #[test]
    fn a_member_of_an_object_expression_is_only_its_declaration() {
        // the place as line:column (in chars), or None: the caller keeps its own search
        let decl = |path: &str, text: &str, needle: &str| {
            let f = FileInfo::new(Path::new(path), text.into());
            let at = text.find(needle).unwrap_or_else(|| panic!("{needle}"));
            f.object_member_decl(at).map(|o| {
                let line = text[..o].matches('\n').count() + 1;
                let col = text[..o].rsplit('\n').next().unwrap().chars().count();
                format!("{line}:{col}")
            })
        };
        let text = "class Host(val other: Host?) {\n\
            \x20   fun play() = 0\n\
            \x20   val a = object : S, T<Int>() {\n\
            \x20       \"é\"; override fun play(n: Int) { play(1); with(other) { play() } }\n\
            \x20       val inner = object : S { override fun play(n: Int) {} }\n\
            \x20       override fun /* why */ stop() {}\n\
            \x20       override fun `open`() {}\n\
            \x20       override val level: Int\n\
            \x20           get() = 1\n\
            \x20       fun S.tone() = 1\n\
            \x20       fun <T> pick(t: T) = t\n\
            \x20       fun work() { fun helper() = 1 }\n\
            \x20   }\n\
            \x20   companion object { fun make() = 1 }\n\
            }\n\
            object Named { fun named() = 1 }\n\
            fun top() = 1\n";
        // a member of an object expression (after supertypes with arguments and type
        // arguments), a nested one, a comment before the name, a backticked soft keyword (the
        // caret after the backtick), a property with a getter; a byte offset after a
        // multi-byte char (é) finds its token
        assert_eq!(decl("/p/A.kt", text, "play(n: Int) { play").as_deref(), Some("4:26"));
        assert_eq!(decl("/p/A.kt", text, "play(n: Int) {}").as_deref(), Some("5:46"));
        assert_eq!(decl("/p/A.kt", text, "stop()").as_deref(), Some("6:31"));
        assert_eq!(decl("/p/A.kt", text, "open`()").as_deref(), Some("7:22"));
        assert_eq!(decl("/p/A.kt", text, "level: Int").as_deref(), Some("8:21"));
        // not this rule: a use, a receiver type, type parameters, a local function, a class
        // member, a companion or named object, the top level, Java
        assert_eq!(decl("/p/A.kt", text, "play(1)"), None);
        assert_eq!(decl("/p/A.kt", text, "S.tone"), None);
        assert_eq!(decl("/p/A.kt", text, "pick("), None);
        assert_eq!(decl("/p/A.kt", text, "helper()"), None);
        assert_eq!(decl("/p/A.kt", text, "play() = 0"), None);
        assert_eq!(decl("/p/A.kt", text, "make()"), None);
        assert_eq!(decl("/p/A.kt", text, "named()"), None);
        assert_eq!(decl("/p/A.kt", text, "top()"), None);
        // a local function after an object without a body, a constructor property and a `when`
        // subject in an object, an `object {` with no supertype (its calls are direct)
        let more = "val m = object : Any()\nfun b() { fun local() = 1; local() }\nval a = object : S {\n    inner class In(val x: Int)\n    val y = when (val t = f()) { else -> t }\n}\nval o = object { fun helper() = 1 }\n";
        for needle in ["local() = 1", "x: Int", "t = f()", "helper()"] {
            assert_eq!(decl("/p/D.kt", more, needle), None, "{needle}");
        }
        let java = "class J { void f() { Runnable r = new Runnable() { public void run() {} }; var x = 1; } }";
        assert_eq!(decl("/p/J.java", java, "x = 1"), None);
        assert_eq!(decl("/p/J.java", java, "run()"), None);
        // a parse error in the object, or an object closed by the wrong bracket: still only the
        // declaration, never the project-wide search
        let broken = "class Host {\n    val a = object : S {\n        override fun play(n: Int) = consume(\n    }\n    fun later() = play(1)\n}\n";
        assert_eq!(decl("/p/B.kt", broken, "play(n: Int)").as_deref(), Some("3:21"));
        let wrong = "val a = object : S {\n    override fun play() {}\n    fun test() { play() }\n]\n";
        assert_eq!(decl("/p/C.kt", wrong, "play() {}").as_deref(), Some("2:17"));
    }

    #[test]
    fn a_local_name_is_used_in_its_scope_and_a_parameter_also_by_name_at_calls() {
        let (i, t) = project(&[
            (
                "/p/A.kt",
                "package a\nfun first(limit: Int): Int {\n    val total = limit\n    return total\n}\nfun second(total: Int) = total\nclass Box(size: Int) {\n    val twice = size * 2\n}\n",
            ),
            (
                "/p/B.kt",
                "package a\nfun other(limit: Int, size: Int) = limit\nfun use() {\n    first(limit = 3)\n    other(limit = 4, size = 5)\n    Box(size = 6)\n    val limit = first(\n        limit = 7,\n    )\n}\n",
            ),
            // in Java `size = 8` is an assignment
            (
                "/p/C.java",
                "package a;\nclass C {\n    int size;\n    Box go() { return new Box(size = 8); }\n    int twice(int n) { return n * 2; }\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        let files = ["/p/A.kt", "/p/B.kt", "/p/C.java"].map(PathBuf::from);
        let place = |f: usize, decl: &str| {
            let text = t.read(&files[f]).unwrap();
            (files[f].clone(), text.find(decl).unwrap())
        };
        let uses_in = |f: usize, decl: &str| {
            let target = place(f, decl);
            let found = r.usages(&target, &files, &|| false);
            let line = |(p, o): (PathBuf, usize)| {
                let n = t.read(&p).unwrap()[..o].matches('\n').count() + 1;
                format!("{}:{n}", p.file_name().unwrap().display())
            };
            let lines: Vec<String> = found.into_iter().map(line).collect();
            (lines.join(" "), r.stays_in_file(&target))
        };
        let uses = |decl: &str| uses_in(0, decl);
        assert_eq!(uses("total = limit"), ("A.kt:4".into(), true));
        assert_eq!(uses("limit: Int"), ("A.kt:3 B.kt:4 B.kt:8".into(), false));
        assert_eq!(uses("total: Int"), ("A.kt:6".into(), false));
        assert_eq!(uses("size: Int"), ("A.kt:8 B.kt:6".into(), false));
        assert_eq!(uses_in(2, "n) {"), ("C.java:5".into(), true));
        assert!(!r.stays_in_file(&place(0, "first")), "a function");
    }

    #[test]
    fn a_kdoc_link_is_a_use_where_it_resolves_from_the_declaration_it_documents() {
        let text = "package geo\n\n/**\n * A box of [width] by [height]; [area] is their product. See [Tools.scale] and [geo.Tools.scale].\n * Not links: [label](https://x.org/width), `[width]`, \\[width].\n * A reference link: [width][Tools] is a link to Tools only.\n */\nclass Box(val width: Int, val height: Int) : Base() {\n    fun area() = width * height\n\n    /** Grows by [step]; [width] here is the box's, not the file's. */\n    fun grow(step: Int) = Box(width + step, height + step)\n}\n\n/** [width] of nothing: the top-level one itself. [missing] is no declaration. */\nval width = 0\n\nopen class Base\n\nobject Tools {\n    /** [scale] */\n    fun scale(k: Int) = k\n}\n\nclass Other(val width: Int) {\n    /** [width] is this class's. */\n    fun twice() = width * 2\n}\n\n/** [T] is the type parameter, not the class. */\nfun <T> keep(x: T): T = x\n\nclass T\n\nclass Failure : Exception() {\n    /** [message] may be the library's: not the top-level one. */\n    fun text() = 1\n}\n\nval message = \"\"\n\ninterface Api {\n    fun load(/** The [id] of the user. */ id: Int): Int\n    fun save(id: Int)\n}\n\nclass Pair2(val a: Int) {\n    /** From [s]. */\n    constructor(s: String) : this(1)\n    fun go(s: Int) = s\n}\n\n/** Shown with [shade]. */\n@JvmName(name = \"shadeIt\")\nfun shade() = 1\n\n/** [length] may be the receiver's. */\nfun String.ext() = 1\n\nval length = 0\n\nclass Ctr {\n    val x = 1\n    companion object {\n        val x = 2\n    }\n    /** [x] */\n    fun f() = 0\n}\n\nopen class Up {\n    private val y = 1\n}\n\nval y = 2\n\nclass Down : Up() {\n    /** [y] is the top-level one: Up's is private. */\n    fun g() = 0\n}\n\n/** ``[Box]`` is code. */\nfun h() = 0\n\nprivate class Hidden {\n    val q = 1\n}\n\nopen class Base2 {\n    val z = 1\n}\n\nclass Sub2 : Base2() {\n    companion object {\n        val z = 2\n    }\n    /** [z] */\n    fun f() = 0\n}\n\ninterface Api2 {\n    companion object {\n        val tag = 1\n    }\n}\n\nval tag = 2\n\nclass Impl2 : Api2 {\n    /** [tag] */\n    fun f() = 0\n}\n";
        let head = "/** Helpers for [width]. */\npackage geo\n\n/** See [width]. */\n/** The real doc. */\nfun stretch(width: Int) = width\n\n/** Uses [Tools.scale]. */\nfun useTools() = 1\n\n/** [geo.Hidden.q]: Hidden is private to its file. */\nfun useHidden() = 1\n\nfun Hidden(x: Int) = x\n";
        let (i, t) = project(&[("/p/Box.kt", text), ("/p/Head.kt", head)]);
        let r = Resolver::new(&i, &t);
        let files = ["/p/Box.kt", "/p/Head.kt"].map(PathBuf::from);
        // each use as `file:line`, with `d` for one in KDoc; `kdoc` off: code uses only
        let uses_with = |needle: &str, skip: usize, kdoc: bool| {
            // (in Box.kt, else in Head.kt)
            let target = match text.find(needle) {
                Some(o) => (files[0].clone(), o + skip),
                None => (files[1].clone(), head.find(needle).unwrap() + skip),
            };
            let names = r.names_of(std::slice::from_ref(&target));
            // (by its name: the test also runs on code without the tag)
            let tag = |a: &Option<Access>| if format!("{a:?}") == "Some(Doc)" { "d" } else { "" };
            let mut out = Vec::new();
            for (f, stem) in files.iter().zip(["Box", "Head"]) {
                let body = t.read(f).unwrap();
                for (_, o, a) in r.usages_with_access(std::slice::from_ref(&target), &names, f, &body, kdoc) {
                    out.push(format!("{stem}:{}{}", body[..o].matches('\n').count() + 1, tag(&a)));
                }
            }
            out.join(" ")
        };
        let uses = |needle: &str, skip: usize| uses_with(needle, skip, true);
        assert_eq!(uses("width: Int, val", 0), "Box:9 Box:12 Box:4d Box:11d");
        assert_eq!(uses("height: Int)", 0), "Box:9 Box:12 Box:4d");
        assert_eq!(uses("area()", 0), "Box:4d");
        assert_eq!(uses("width = 0", 0), "Box:15d");
        assert_eq!(uses("step: Int", 0), "Box:12 Box:12 Box:11d");
        // a qualified link, also from another file of the package
        assert_eq!(uses("scale(k", 0), "Box:4d Box:4d Box:21d Head:8d");
        assert_eq!(uses("Tools {", 0), "Box:4d Box:4d Box:6d Head:8d");
        assert_eq!(uses("width: Int) {", 0), "Box:27 Box:26d");
        // a type parameter hides the class; a library supertype or an extension's receiver may
        // have the member
        // (its code uses are the resolver's own: only no KDoc place is asked here)
        assert!(!uses("class T\n", 6).contains('d'));
        assert_eq!(uses("message = ", 0), "");
        assert_eq!(uses("length = 0", 0), "");
        // a comment on a parameter or a constructor documents no declaration after it; one
        // over an annotation with arguments does
        assert_eq!(uses("id: Int)\n}", 0), "");
        assert_eq!(uses("s: Int) = s", 0), "Box:50");
        assert_eq!(uses("shade() = 1", 0), "Box:53d");
        // nor a comment before `package`, or one with another KDoc comment after it
        assert_eq!(uses("width: Int) = width", 0), "Head:6");
        // own members before the companion's; a private member above is not inherited
        assert_eq!(uses("x = 1\n", 0), "Box:67d");
        assert_eq!(uses("x = 2\n", 0), "");
        assert_eq!(uses("y = 1\n", 0), "");
        assert_eq!(uses("y = 2\n", 0), "Box:78d");
        // a link in a double-backtick code span; a private class of another file
        assert_eq!(uses("Box(val", 0), "Box:12");
        assert_eq!(uses("class Hidden", 6), "");
        assert_eq!(uses("q = 1", 0), "");
        // the same in the default package, where a qualified name has no package part
        let bare = "private class Lone {\n    val w = 1\n}\n";
        let user = "/** [Lone.w] */\nfun f() = 0\n";
        let (bi, bt) = project(&[("/p/Bare.kt", bare), ("/p/User.kt", user)]);
        let br = Resolver::new(&bi, &bt);
        let target = (PathBuf::from("/p/Bare.kt"), bare.find("w = 1").unwrap());
        let names = br.names_of(std::slice::from_ref(&target));
        let user_path = PathBuf::from("/p/User.kt");
        let found = br.usages_with_access(std::slice::from_ref(&target), &names, &user_path, &bt.read(&user_path).unwrap(), true);
        assert!(found.is_empty(), "{found:?}");
        // an inherited member before the companion's; an interface's companion is not in scope
        assert_eq!(uses("z = 1", 0), "Box:97d");
        assert_eq!(uses("z = 2", 0), "");
        assert_eq!(uses("tag = 1", 0), "");
        assert_eq!(uses("tag = 2", 0), "Box:110d");
        // the count beside a declaration reads no KDoc
        assert_eq!(uses_with("Tools {", 0, false), "");
        // Rename reads no comment: its places are the code names only, as before
        let line = |o: usize| text[..o].matches('\n').count() + 1;
        let renamed: Vec<usize> =
            crate::refactor::occurrences(text, "width").into_iter().map(|o| line(o.start)).collect();
        assert_eq!(renamed, [8, 9, 12, 16, 25, 27]);
    }

    #[test]
    fn a_local_after_a_raw_string_that_ends_in_more_than_three_quotes_is_read() {
        let (i, t) = project(&[(
            "/p/A.kt",
            "package a\nfun check(text: String) {\n    require(\"\"\"key=\"${'$'}{v}\"\"\"\" in text)\n    val parts = Regex(\"\"\"(\\w+)=\"(\\w+)\"\"\"\").findAll(text)\n    println(parts)\n}\nfun other() { val parts = 1 }\n",
        )]);
        let r = Resolver::new(&i, &t);
        let file = PathBuf::from("/p/A.kt");
        let text = t.read(&file).unwrap();
        let target = (file.clone(), text.find("parts = Regex").unwrap());
        let lines: Vec<usize> = r
            .usages(&target, std::slice::from_ref(&file), &|| false)
            .into_iter()
            .map(|(_, o)| text[..o].matches('\n').count() + 1)
            .collect();
        assert_eq!((lines, r.stays_in_file(&target)), (vec![5], true));
    }

    #[test]
    fn a_literal_past_int_is_long() {
        assert_eq!(num_type("3000000000", false), "Long");
        assert_eq!(num_type("3_000_000_000", false), "Long");
        assert_eq!(num_type("2147483647", false), "Int");
        assert_eq!(num_type("0xFFFFFFFF", false), "Long", "past Int in hex too");
        assert_eq!(num_type("0x7FFFFFFF", false), "Int");
        assert_eq!(num_type("0b101", false), "Int");
        assert_eq!(num_type("0xFF000000", true), "Int", "a Java color is an int");
        assert_eq!(num_type("0xFF000000L", true), "Long");
    }

    #[test]
    fn a_function_inside_a_function_is_a_local_name() {
        let src = "package a
class Seat(val row: Int)
fun box(n: Int) = 1
fun outer(s: Seat) {
    box(0)
    fun box(size: Int, deep: Int = 1): Seat = s
    fun twin() = Seat(2)
    box(size = 3).row
    twin().row
    listOf(1).map(::twin)
    val box = box(4)
    println(box)
    box(5)
    val o = object : Runnable {
        override fun run() { }
        fun step() = 1
    }
    o.step()
    run()
    fun box2(box: (Int) -> Int, last: Int) = box(last)
}
fun other() = box(7)
fun again(last: Int) {
    val last = last + 1
}
fun twice(act: (Int) -> Int) {
    val act: (Int) -> Int = act
}
";
        let (i, t) = project(&[("/p/A.kt", src)]);
        let r = Resolver::new(&i, &t);
        // the line of the declaration of the `n`-th `name`, local or not
        let line = |name: &str, n: usize| {
            let f = r.file(Path::new("/p/A.kt")).unwrap();
            let o = crate::refactor::occurrences(src, name)[n - 1].start;
            let at = match r.resolve(&f, o) {
                Res::Local(at) => at,
                Res::Decls(v) => v[0].1,
                _ => return 0,
            };
            src[..at].matches('\n').count() + 1
        };
        assert_eq!(line("box", 2), 3, "not declared yet");
        assert_eq!(line("box", 3), 6, "its own name");
        assert_eq!(line("box", 4), 6);
        assert_eq!(line("size", 2), 6, "a named argument is its parameter");
        assert_eq!(line("row", 2), 2, "by the declared type");
        assert_eq!(line("row", 3), 2, "by its expression");
        assert_eq!(line("twin", 3), 7, "a reference");
        assert_eq!(line("box", 6), 6, "a variable is not known in its own value");
        assert_eq!(line("box", 7), 11, "the variable");
        assert_eq!(line("box", 8), 11, "a visible variable is meant, as on master");
        assert_eq!(line("run", 2), 0, "a member of the object, not a local function");
        assert_eq!(line("step", 1), 0, "the same at its own name");
        assert_eq!(line("box", 10), 20, "a parameter that is a function");
        assert_eq!(line("last", 2), 20, "a parameter after a function type");
        assert_eq!(line("box", 11), 3, "outside the function");
        assert_eq!(line("last", 5), 23, "the parameter, not the new variable");
        assert_eq!(line("act", 3), 26, "also after a type with an arrow");
    }

    #[test]
    fn the_innermost_name_that_takes_the_call_is_meant() {
        let src = "package a
fun log(s: String) = 1
fun outer(v: Any, act: () -> Unit) {
    fun log(a: Int, m: Map<Int, Int> = mapOf(), f: (Int) -> Unit = { x -> }) {
        log(a + 1)
    }
    log(1, mapOf())
    log()
    log(1) { }
    fun two(a: Int) = 1
    fun two(a: Int, b: Int) = 2
    two(1)
    two(1, 2)
    fun all(vararg n: Int) = 3
    all(1, 2, 3)
    if (v is String) {
        val two = { n: Int -> n }
        two(1)
    }
    val view = find(1)
    (view as String).length
    var n = 0
    ++n
    val sum = 1 +
        (n)
    val pick = if (n > 0)
        (n) else (n + 1)
    println(sum + pick)
}
fun far() = log(1, mapOf())
fun button(tap: (() -> Unit)? = null) {
    val tap = tap ?: {}
    tap()
    fun page(n: Int) = Page(n)
    val page: Page = page(1)
    page(2)
    val pair = 1 to
        (tap)
    val end = pair
    class Box<T>(val t: T) where T : Any {
        fun grab(n: Int) = n
    }
    var next = 0
    val id = next++
    println(id)
    val low = next--
    (low as Any).hashCode()
}
enum class Kind {
    A {
        override fun label() = toString()
    };
    abstract fun label(): String
}
class Page(val n: Int)
";
        let (i, t) = project(&[("/p/A.kt", src)]);
        let r = Resolver::new(&i, &t);
        let f = r.file(Path::new("/p/A.kt")).unwrap();
        let line = |name: &str, n: usize| {
            let o = crate::refactor::occurrences(src, name)[n - 1].start;
            let at = match r.resolve(&f, o) {
                Res::Local(at) => at,
                Res::Decls(v) => v[0].1,
                _ => return 0,
            };
            src[..at].matches('\n').count() + 1
        };
        assert_eq!(line("log", 3), 4, "it calls itself");
        assert_eq!(line("log", 4), 4);
        assert_ne!(line("log", 5), 4, "the local one needs an argument");
        assert_eq!(line("log", 6), 4, "with a lambda after it");
        assert_eq!(line("two", 3), 10);
        assert_eq!(line("two", 4), 11);
        assert_eq!(line("all", 2), 14, "any number of arguments");
        assert_eq!(line("two", 6), 17, "a lambda in an inner block");
        assert_eq!(line("view", 2), 20, "a cast on the next line");
        assert_eq!(line("n", 5), 22, "the next line starts with ++");
        assert_eq!(line("tap", 3), 31, "the parameter, in the value of the new one");
        assert_eq!(line("tap", 4), 32, "the nearest variable, also when its type is not known");
        assert_eq!(line("page", 4), 35, "also when its type is no function");
        assert_eq!(line("id", 2), 44, "its value ends at the ++");
        assert_eq!(line("low", 2), 46, "also before a `(`");
        assert_ne!(line("grab", 1), 41, "a member of a class with `where`");
        assert_ne!(line("label", 1), 51, "a member of an enum entry");
        // a later line is never in the value: the name there is the new variable
        let ends = [
            "a", "a.b()", "a[0]", "a { }", "a!!", "a++", "!a", "1", "\"s $a\"", "this", "this@P", "null",
            "a as T?", "a as? T", "a as List<T>", "a as List<*>", "T::class", "a > b", "a ?: continue",
            "a ?: return", "a ?: return b", "a ?: return@f b", "if (a) b else c", "a to b", "a !in b",
            "this@A to b", "a as T", "super.a", "a to", "a in", "a ?:", "a +", "if (a)",
        ];
        for v in ends {
            let text = format!("package a\nfun f(x: Int) {{\n    val x = {v}\n    (x).go()\n    [x]\n}}\n");
            let (i, t) = project(&[("/p/V.kt", &text)]);
            let r = Resolver::new(&i, &t);
            let f = r.file(Path::new("/p/V.kt")).unwrap();
            let decl = text.find("val x").unwrap() + 4;
            for o in crate::refactor::occurrences(&text, "x").into_iter().skip(2) {
                assert_eq!(r.resolve(&f, o.start), Res::Local(decl), "after `{v}`");
            }
        }
        {
            // in the value: the brackets opened on its line, up to `;`
            let text = "package a\nfun g(x: Int, y: Int) {\n    val x = listOf(\n        x,\n    ); val y = y; y.go()\n    for (z in listOf(x)) z.go()\n}\n";
            let (i, t) = project(&[("/p/W.kt", text)]);
            let r = Resolver::new(&i, &t);
            let f = r.file(Path::new("/p/W.kt")).unwrap();
            let at = |name: &str, n: usize| r.resolve(&f, crate::refactor::occurrences(text, name)[n - 1].start);
            let param = |name: &str| Res::Local(text.find(&format!("{name}: Int")).unwrap());
            assert_eq!(at("x", 3), param("x"), "on the next line, in brackets of the value");
            assert_eq!(at("y", 3), param("y"));
            assert_eq!(at("y", 4), Res::Local(text.find("val y").unwrap() + 4), "after `;`");
            assert_eq!(at("x", 4), Res::Local(text.find("val x").unwrap() + 4));
            assert_eq!(at("z", 2), Res::Local(text.find("z in").unwrap()));
        }
        {
            // the parameters of a `= value` body, `vararg`, an object with `<*>`
            let text = "package a\nfun outer(count: Int) {\n    fun apply(t: (Int) -> Int, count: Int) =\n        t(count)\n    println(count)\n    fun note(tag: Int, vararg m: Int) = tag\n    note()\n    note(1, 2)\n    val tick = 1\n    fun tick() = 2\n    tick()\n    val obj = object : Base<List<*>>() {\n        fun inspect() = 1\n    }\n    val r = String::class.hashCode() * run {\n        fun factor() = 2\n        factor()\n    }\n}\nopen class Base<T>\n";
            let (i, t) = project(&[("/p/X.kt", text)]);
            let r = Resolver::new(&i, &t);
            let f = r.file(Path::new("/p/X.kt")).unwrap();
            let at = |name: &str, n: usize| r.resolve(&f, crate::refactor::occurrences(text, name)[n - 1].start);
            let decl = |s: &str| Res::Local(text.find(s).unwrap());
            assert_eq!(at("count", 3), decl("count: Int) ="), "in the value");
            assert_eq!(at("count", 4), decl("count: Int) {"), "after the value");
            assert_ne!(at("note", 2), decl("note("), "the tag is needed");
            assert_eq!(at("note", 3), decl("note("));
            assert_eq!(at("tick", 3), decl("tick = 1"), "a visible variable, also before a nearer function");
            assert!(!matches!(at("inspect", 1), Res::Local(_)), "a member of the object");
            assert_eq!(at("factor", 2), decl("factor("), "a product before a lambda");
        }
        // Find usages of the local function: the calls in its scope, not `far`
        let at = crate::refactor::occurrences(src, "log")[1].start;
        let here: DeclRef = (PathBuf::from("/p/A.kt"), at);
        assert!(r.stays_in_file(&here));
        let uses = r.usages_in(&[here], Path::new("/p/A.kt"), &Arc::from(src));
        assert_eq!(uses.len(), 3, "{uses:?}");
    }

    #[test]
    fn a_name_in_a_string_template_is_a_use() {
        let (i, t) = project(&[
            ("/p/Seat.kt", "package a\nclass Seat(val name: String)\n"),
            (
                "/p/U.kt",
                "package a\nfun show(text: String) = 1\nfun show(n: Int) = 2\nfun f(seat: Seat, n: Int) {\n    println(\"Hi ${seat.name}, $n \\$n\")\n    show(\"$n\")\n    \"${seat.name}\".also { show(it) }\n}\n",
            ),
            (
                "/p/J.java",
                "package a;\nclass J {\n    String m(Seat seat) { return \"${seat.name}\"; }\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/U.kt", "seat", 2), "local");
        assert_eq!(at(&r, "/p/U.kt", "name", 1), "/p/Seat.kt:2");
        assert_eq!(at(&r, "/p/U.kt", "n", 3), "local");
        assert_eq!(at(&r, "/p/U.kt", "show", 3), "/p/U.kt:2", "a template is a String");
        let uses = usages_of(&r, "/p/Seat.kt", "name", 2, &["/p/U.kt", "/p/J.java"]);
        assert_eq!(uses, ["/p/U.kt:5", "/p/U.kt:7"], "Java has no templates");
    }

    #[test]
    fn brackets_in_a_string_do_not_move_the_ones_after_it() {
        for value in ["\"${s.count { it == '}' }}\"", "\"${s.count { it == '{' }}\"", "\"${s.get(}\""] {
            let u = format!(
                "package a\nclass A(val s: String) {{\n    fun f() {{\n        val x = {value}\n    }}\n    fun g() = this\n}}\nfun s() = 1\nfun h() = s()\n"
            );
            let (i, t) = project(&[("/p/U.kt", &u)]);
            let r = Resolver::new(&i, &t);
            let last = crate::refactor::occurrences(&u, "s").len();
            assert_eq!(at(&r, "/p/U.kt", "s", last), "/p/U.kt:8", "not the property of A: {value}");
            let f = r.file(Path::new("/p/U.kt")).unwrap();
            let open = (0..f.toks.len()).find(|&k| f.t(k) == "{").unwrap();
            assert_eq!(f.pair(open).map(|k| f.text[..f.start(k)].matches('\n').count() + 1), Some(7), "the class: {value}");
        }
    }

    /// The code in a template says nothing about the type of the string or the end of its expression.
    #[test]
    fn a_string_with_code_in_it_is_a_string() {
        for value in [
            "\"${n ?: 0}\"", "\"${n as Int}\"", "\"${n == 0}\"", "\"is ${n != 0} $n\"", "\"a $n b ${n ?: \"${n as Int}\"} c $n\"", "\"$n${n ?: 0}$n\"",
            "\"\"\"${\n    n\n} and ${\n    n ?: 0\n}\"\"\"", "\"${if (n == 0) n else 1}\"", "if (n == 0) \"${n}\" else \"${n ?: 0}\"",
        ] {
            let u = format!(
                "package a\nfun show(s: String) = 1\nfun show(n: Int) = 2\nfun f(n: Int) {{\n    val s = {value}\n    show(s)\n    show({value})\n}}\n"
            );
            let (i, t) = project(&[("/p/U.kt", &u)]);
            let r = Resolver::new(&i, &t);
            assert_eq!(at(&r, "/p/U.kt", "show", 3), "/p/U.kt:2", "a variable: {value}");
            assert_eq!(at(&r, "/p/U.kt", "show", 4), "/p/U.kt:2", "an argument: {value}");
        }
    }

    #[test]
    fn a_star_import_of_an_object_or_enum_brings_in_its_members() {
        let (i, t) = project(&[
            (
                "/p/Color.kt",
                "package c\nenum class Color {\n    RED,\n    GREEN\n}\n",
            ),
            (
                "/p/Keys.kt",
                "package c\nobject Keys {\n    const val ID = 1\n    fun key() = 2\n}\n",
            ),
            (
                "/p/U.kt",
                "package a\nimport c.Color.*\nimport c.Keys.*\nfun zz() = RED to ID + key()\n",
            ),
            (
                "/p/Util.java",
                "package c;\nclass Util {\n    static int max(int a, int b) { return a; }\n}\n",
            ),
            (
                "/p/J.java",
                "package a;\nimport static c.Util.*;\nclass J {\n    int m() { return max(1, 2); }\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/U.kt", "RED", 1), "/p/Color.kt:3");
        assert_eq!(at(&r, "/p/U.kt", "ID", 1), "/p/Keys.kt:3");
        assert_eq!(at(&r, "/p/U.kt", "key", 1), "/p/Keys.kt:4");
        assert_eq!(at(&r, "/p/J.java", "max", 1), "/p/Util.java:3");
    }

    #[test]
    fn a_name_in_test_and_production_code_means_the_one_of_the_same_kind() {
        let (main, test) = ("/p/src/main/java/a/Fake.kt", "/p/src/test/java/a/Fake.kt");
        let (i, t) = project(&[
            (main, "package a\nclass Fake\n"),
            (test, "package a\n\nclass Fake\n"),
            (
                "/p/src/main/java/a/U.kt",
                "package a\nfun zz(x: Fake) = 1\n",
            ),
            (
                "/p/src/test/java/a/T.kt",
                "package a\nfun yy(x: Fake) = 1\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(
            at(&r, "/p/src/main/java/a/U.kt", "Fake", 1),
            format!("{main}:2")
        );
        assert_eq!(
            at(&r, "/p/src/test/java/a/T.kt", "Fake", 1),
            format!("{test}:3")
        );
    }

    #[test]
    fn a_member_is_found_through_the_declared_type_of_its_receiver() {
        let (i, t) = project(&[
            (
                "/p/Dao.kt",
                "package a\ninterface Dao {\n    fun insert(u: Int)\n}\nclass Cache {\n    fun insert(k: String) {}\n}\n",
            ),
            (
                "/p/Repo.kt",
                "package a\nclass Repo(private val dao: Dao, private val cache: Cache) {\n    fun save() {\n        dao.insert(1)\n        cache.insert(\"k\")\n        val local = Cache()\n        local.insert(\"x\")\n    }\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/Repo.kt", "insert", 1), "/p/Dao.kt:3");
        assert_eq!(at(&r, "/p/Repo.kt", "insert", 2), "/p/Dao.kt:6");
        assert_eq!(
            at(&r, "/p/Repo.kt", "insert", 3),
            "/p/Dao.kt:6",
            "`val local = Cache()`"
        );
    }

    #[test]
    fn imports_aliases_stars_and_same_package_pick_the_class() {
        let (i, t) = project(&[
            ("/p/a/User.kt", "package a\nclass User\n"),
            ("/p/b/User.kt", "package b\nclass User\n"),
            (
                "/p/c/Use.kt",
                "package c\nimport b.User\nimport a.User as AUser\nval x: User? = null\nval y: AUser? = null\n",
            ),
            (
                "/p/d/Star.kt",
                "package d\nimport a.*\nval z: User? = null\n",
            ),
            ("/p/b/Same.kt", "package b\nval w: User? = null\n"),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(
            at(&r, "/p/c/Use.kt", "User", 3),
            "/p/b/User.kt:2",
            "the explicit import"
        );
        assert_eq!(
            at(&r, "/p/c/Use.kt", "AUser", 2),
            "/p/a/User.kt:2",
            "the alias"
        );
        assert_eq!(
            at(&r, "/p/d/Star.kt", "User", 1),
            "/p/a/User.kt:2",
            "the star import"
        );
        assert_eq!(
            at(&r, "/p/b/Same.kt", "User", 1),
            "/p/b/User.kt:2",
            "the same package"
        );
    }

    #[test]
    fn named_arguments_and_copy_mean_the_constructor_property() {
        let (i, t) = project(&[
            (
                "/p/S.kt",
                "package a\ndata class State(\n    val failureText: String? = null,\n    val title: Item? = null,\n) {\n    data class Item(val text: String)\n}\ndata class Other(val failureText: String?)\n",
            ),
            (
                "/p/U.kt",
                "package a\nfun f(s: State) {\n    State(failureText = \"x\")\n    s.copy(failureText = null)\n    Other(failureText = \"y\")\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/U.kt", "failureText", 1), "/p/S.kt:3");
        assert_eq!(at(&r, "/p/U.kt", "failureText", 2), "/p/S.kt:3", "copy()");
        assert_eq!(at(&r, "/p/U.kt", "failureText", 3), "/p/S.kt:8");
        // a nested class is seen from the constructor's parameters
        assert_eq!(at(&r, "/p/S.kt", "Item", 1), "/p/S.kt:6");
    }

    #[test]
    fn overloads_are_told_apart_by_arguments() {
        let (i, t) = project(&[
            (
                "/p/W.java",
                "package a;\npublic class W {\n    public static boolean available() {\n        return available(false);\n    }\n    public static boolean available(final boolean strict) {\n        return true;\n    }\n}\n",
            ),
            (
                "/p/M.kt",
                "package a\nclass Config\nclass Configs(val all: List<Config>)\nobject Mapper {\n    fun map(c: Config): Int = 1\n    fun map(cs: Configs): List<Int> = cs.all.map { map(it) }\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(
            at(&r, "/p/W.java", "available", 2),
            "/p/W.java:6",
            "one argument"
        );
        assert_eq!(
            at(&r, "/p/M.kt", "map", 4),
            "/p/M.kt:5",
            "`it` of a List<Config>"
        );
    }

    #[test]
    fn a_call_through_an_override_counts_for_the_overridden_member_but_the_override_does_not() {
        let (i, t) = project(&[
            (
                "/p/R.kt",
                "package a\ninterface Repo {\n    fun load(): Int\n}\nclass RealRepo : Repo {\n    override fun load() = 1\n}\n",
            ),
            (
                "/p/U.kt",
                "package a\nfun f(r: Repo, real: RealRepo) {\n    r.load()\n    real.load()\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        let all = ["/p/R.kt", "/p/U.kt"];
        assert_eq!(
            usages_of(&r, "/p/R.kt", "load", 3, &all),
            ["/p/U.kt:3", "/p/U.kt:4"]
        );
        assert_eq!(
            at(&r, "/p/U.kt", "load", 2),
            "/p/R.kt:6",
            "goes to the override"
        );
    }

    #[test]
    fn java_statics_from_kotlin_and_from_a_subclass() {
        let (i, t) = project(&[
            (
                "/p/Base.java",
                "package a;\npublic class Base {\n    protected static final String EXTRA = \"e\";\n    public static float dp(float v, Object c) { return v; }\n}\n",
            ),
            (
                "/p/Sub.kt",
                "package a\nclass Sub : Base() {\n    val e = EXTRA\n    val d = Base.dp(1f, this)\n    companion object {\n        const val EXTRA = \"mine\"\n    }\n}\nclass Far {\n    val e = Base.EXTRA\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/Sub.kt", "dp", 1), "/p/Base.java:4");
        assert_eq!(
            at(&r, "/p/Sub.kt", "EXTRA", 1),
            "/p/Sub.kt:6",
            "its own companion first"
        );
        assert_eq!(at(&r, "/p/Sub.kt", "EXTRA", 3), "/p/Base.java:3");
    }

    #[test]
    fn a_java_array_parameter_is_not_variadic_but_three_dots_are() {
        let (i, t) = project(&[
            (
                "/p/J.java",
                "package a;\npublic class J {\n    public static String join(String[] p) { return \"\"; }\n    public static String join(String a, String b) { return a; }\n    public static String cat(String... p) { return \"\"; }\n    public static String cat(String a, String b) { return a; }\n}\n",
            ),
            (
                "/p/U.kt",
                "package a\nval x = J.join(\"a\", \"b\")\nval y = J.cat(\"a\", \"b\")\nval z = J.cat(\"a\", \"b\", \"c\")\nval w = J.cat()\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(
            at(&r, "/p/U.kt", "join", 1),
            "/p/J.java:4",
            "an array takes one argument"
        );
        assert_eq!(
            at(&r, "/p/U.kt", "cat", 1),
            "/p/J.java:6",
            "fixed arity beats `...`"
        );
        assert_eq!(
            at(&r, "/p/U.kt", "cat", 2),
            "/p/J.java:5",
            "`...` takes three"
        );
        assert_eq!(
            at(&r, "/p/U.kt", "cat", 3),
            "/p/J.java:5",
            "`...` takes none"
        );
    }

    #[test]
    fn a_local_shadows_a_member_of_the_same_name() {
        let (i, t) = project(&[
            ("/p/D.kt", "package a\ndata class Details(val max: Int?)\n"),
            (
                "/p/U.kt",
                "package a\nclass U(val max: Int) {\n    fun f(details: Details?): Int {\n        val max = details?.max ?: 5\n        return max\n    }\n    fun g() = max\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/U.kt", "max", 3), "/p/D.kt:2", "`details?.max`");
        assert_eq!(at(&r, "/p/U.kt", "max", 4), "local");
        assert_eq!(at(&r, "/p/U.kt", "max", 5), "/p/U.kt:2", "the property");
    }

    #[test]
    fn lambda_parameters_get_their_type_from_the_function_they_are_passed_to() {
        let (i, t) = project(&[
            (
                "/p/S.kt",
                "package a\ndata class Data(val failureText: String?)\nclass Holder\nfun Holder.updateIfSuccess(update: (Data) -> Data) {}\n",
            ),
            (
                "/p/U.kt",
                "package a\nfun f(h: Holder) {\n    h.updateIfSuccess(update = { current -> current.copy(failureText = null) })\n    h.updateIfSuccess { it.copy(failureText = \"x\") }\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(
            at(&r, "/p/U.kt", "failureText", 1),
            "/p/S.kt:2",
            "a named lambda argument"
        );
        assert_eq!(
            at(&r, "/p/U.kt", "failureText", 2),
            "/p/S.kt:2",
            "a trailing lambda"
        );
    }

    #[test]
    fn invoking_a_use_case_property_gives_its_invoke_return_type() {
        let (i, t) = project(&[
            (
                "/p/S.kt",
                "package a\nclass Flow(val attempts: Int?)\nclass GetFlow {\n    operator fun invoke(): Flow? = null\n}\nclass Other(val attempts: Int)\n",
            ),
            (
                "/p/U.kt",
                "package a\nclass U(private val getFlow: GetFlow) {\n    fun f() {\n        val flow = getFlow()\n        val n = flow?.attempts\n    }\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/U.kt", "attempts", 1), "/p/S.kt:2");
    }

    #[test]
    fn an_extension_receiver_type_counts_as_a_use_of_the_type() {
        let (i, t) = project(&[
            ("/p/S.kt", "package a\nclass Shortcut\n"),
            (
                "/p/U.kt",
                "package a\nprivate fun Shortcut.toDomain() = 1\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(
            usages_of(&r, "/p/S.kt", "Shortcut", 2, &["/p/U.kt"]),
            ["/p/U.kt:2"]
        );
    }

    fn graph(r: &Resolver) -> HiltGraph {
        let mut g = HiltGraph::default();
        while !g.refresh(r, &|| false) {}
        g
    }

    fn providers(
        r: &Resolver,
        g: &HiltGraph,
        path: &str,
        line: usize,
        param: Option<usize>,
    ) -> Vec<String> {
        g.sites()
            .filter(|s| s.owner.0 == Path::new(path) && s.param == param)
            .filter(|s| {
                r.texts.read(&s.owner.0).unwrap()[..s.at]
                    .matches('\n')
                    .count()
                    + 1
                    == line
            })
            .flat_map(|s| g.providers_of(s))
            .map(|b| {
                let t = r.texts.read(&b.decl.0).unwrap();
                format!(
                    "{}:{}",
                    b.decl.0.display(),
                    t[..b.decl.1].matches('\n').count() + 1
                )
            })
            .collect()
    }

    #[test]
    fn hilt_matches_type_and_qualifier_like_dagger() {
        let (i, t) = project(&[
            (
                "/p/m/src/main/java/a/Q.kt",
                "package a\n@Qualifier\nannotation class Io\n@Qualifier\nannotation class Main\ninterface Repo\nclass RealRepo @Inject constructor() : Repo\nclass Dispatcher\n",
            ),
            (
                "/p/m/src/main/java/a/Mod.kt",
                "package a\n@Module\nobject Mod {\n    @Provides\n    @Io\n    fun io(): Dispatcher = Dispatcher()\n    @Provides @Main fun main(): Dispatcher = Dispatcher()\n}\n@Module\ninterface Binds {\n    @Binds\n    fun repo(impl: RealRepo): Repo\n}\n",
            ),
            (
                "/p/m/src/main/java/a/Vm.kt",
                "package a\nclass Vm\n@Inject constructor(\n    private val repo: Lazy<Repo>,\n    @Io private val io: Dispatcher,\n    @Main val main: Dispatcher,\n)\n",
            ),
            (
                "/p/m/src/test/java/a/FakeMod.kt",
                "package a\n@Module\ninterface FakeBinds {\n    @Binds\n    fun repo(impl: RealRepo): Repo\n}\n",
            ),
            (
                "/p/m/src/main/java/a/Act.java",
                "package a;\npublic class Act {\n    @Inject\n    @Io\n    Dispatcher dispatcher;\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        let g = graph(&r);
        let vm = "/p/m/src/main/java/a/Vm.kt";
        assert_eq!(
            providers(&r, &g, vm, 4, Some(0)),
            ["/p/m/src/main/java/a/Mod.kt:12"],
            "@Binds, not the test module; Lazy<T> is T"
        );
        assert_eq!(
            providers(&r, &g, vm, 5, Some(1)),
            ["/p/m/src/main/java/a/Mod.kt:6"],
            "@Io"
        );
        assert_eq!(
            providers(&r, &g, vm, 6, Some(2)),
            ["/p/m/src/main/java/a/Mod.kt:7"],
            "@Main"
        );
        assert_eq!(
            providers(&r, &g, "/p/m/src/main/java/a/Act.java", 5, None),
            ["/p/m/src/main/java/a/Mod.kt:6"],
            "a Java field"
        );
        // the @Binds function takes the @Inject class
        assert_eq!(
            providers(&r, &g, "/p/m/src/main/java/a/Mod.kt", 12, Some(0)),
            ["/p/m/src/main/java/a/Q.kt:7"]
        );
    }

    #[test]
    fn hilt_links_survive_a_change_to_only_the_providing_file() {
        let repo = "/p/src/main/java/a/Repo.kt";
        let vm = "/p/src/main/java/a/Vm.kt";
        let (mut i, mut t) = project(&[
            (repo, "package a\nclass Repo @Inject constructor()\n"),
            (
                vm,
                "package a\nclass Vm @Inject constructor(\n    val repo: Repo,\n)\n",
            ),
        ]);
        let mut g = {
            let r = Resolver::new(&i, &t);
            let g = graph(&r);
            assert_eq!(providers(&r, &g, vm, 3, Some(0)), [format!("{repo}:2")]);
            g
        };
        // an import above the class moves it; only Repo.kt is read again
        let moved = "package a\n\nimport javax.inject.Inject\n\nclass Repo @Inject constructor()\n";
        i.update(Path::new(repo), moved);
        t.open.insert(PathBuf::from(repo), Arc::from(moved));
        let r = Resolver::new(&i, &t);
        while !g.refresh(&r, &|| false) {}
        assert_eq!(providers(&r, &g, vm, 3, Some(0)), [format!("{repo}:5")]);
        let b = g.files[Path::new(repo)].1.providers[0].clone();
        assert_eq!(g.injected_in(&b).len(), 1, "Injected in");
    }

    #[test]
    fn hilt_assisted_inject_is_read_from_the_tokens_not_a_cut_of_the_text() {
        let vm = "/p/src/main/java/a/Vm.kt";
        let plain = "/p/src/main/java/a/Plain.kt";
        let java = "/p/src/main/java/a/JVm.java";
        // a long class with multibyte text where a byte cut of its header could land
        let pads: Vec<String> = (0..3)
            .map(|n| {
                format!(
                    "package a\nclass Vm{n} @AssistedInject constructor(@Assisted val id: String, val dep: Dep) {{\n{}    // {}\n}}\n",
                    " ".repeat(n),
                    "—".repeat(400)
                )
            })
            .collect();
        let mut files: Vec<(String, String)> = vec![
            (
                "/p/src/main/java/a/Dep.kt".into(),
                "package a\nclass Dep @Inject constructor()\n".into(),
            ),
            (
                vm.into(),
                "package a\nclass Vm @AssistedInject constructor(@Assisted val id: String, val dep: Dep)\n".into(),
            ),
            (
                plain.into(),
                "package a\nclass Plain @Inject constructor(val dep: Dep) {\n    // was @AssistedInject once\n    class Inner @AssistedInject constructor()\n}\n".into(),
            ),
            (
                java.into(),
                "package a;\nclass JVm {\n    @AssistedInject\n    JVm(@Assisted String id, Dep dep) {}\n}\n".into(),
            ),
        ];
        for (n, t) in pads.iter().enumerate() {
            files.push((format!("/p/src/main/java/a/Long{n}.kt"), t.clone()));
        }
        let refs: Vec<(&str, &str)> = files
            .iter()
            .map(|(p, t)| (p.as_str(), t.as_str()))
            .collect();
        let (i, t) = project(&refs);
        let r = Resolver::new(&i, &t);
        let g = graph(&r);
        let at = |p: &str, name: &str| (PathBuf::from(p), t.open[Path::new(p)].find(name).unwrap());
        assert!(
            g.binding(&at(vm, "Vm @")).is_none(),
            "its factory builds it"
        );
        assert_eq!(
            providers(&r, &g, vm, 2, Some(1)),
            ["/p/src/main/java/a/Dep.kt:2"]
        );
        assert!(
            g.binding(&at(plain, "Plain @")).is_some(),
            "a comment or nested class does not count"
        );
        assert!(g.binding(&at(java, "JVm {")).is_none());
        assert_eq!(
            providers(&r, &g, java, 4, Some(1)),
            ["/p/src/main/java/a/Dep.kt:2"]
        );
        for n in 0..3 {
            let p = format!("/p/src/main/java/a/Long{n}.kt");
            assert_eq!(
                providers(&r, &g, &p, 2, Some(1)),
                ["/p/src/main/java/a/Dep.kt:2"]
            );
        }
    }

    #[test]
    fn hilt_multibindings_give_a_set_every_contribution() {
        let (i, t) = project(&[(
            "/p/src/main/java/a/M.kt",
            "package a\ninterface Nav\nclass A @Inject constructor() : Nav\nclass B @Inject constructor() : Nav\n@Module\ninterface M {\n    @Binds @IntoSet fun a(x: A): Nav\n    @Binds\n    @IntoSet\n    fun b(x: B): Nav\n}\nclass Host @Inject constructor(val navs: Set<@JvmSuppressWildcards Nav>, @Assisted val id: String)\n",
        )]);
        let r = Resolver::new(&i, &t);
        let g = graph(&r);
        assert_eq!(
            providers(&r, &g, "/p/src/main/java/a/M.kt", 12, Some(0)),
            ["/p/src/main/java/a/M.kt:7", "/p/src/main/java/a/M.kt:10"]
        );
        assert!(
            g.sites().all(|s| s.param != Some(1)),
            "an @Assisted parameter is not injected"
        );
        assert!(
            !is_test_path(Path::new("/tmp/snap-test/app/src/main/A.kt")),
            "a folder above the project"
        );
        assert!(
            is_test_path(Path::new("/p/core-test/src/main/A.kt"))
                && is_test_path(Path::new("/p/a/src/androidTest/A.kt"))
        );
    }

    #[test]
    fn an_explicit_import_wins_over_the_package_also_for_a_library_class() {
        let (i, t) = project(&[
            ("/p/a/Request.kt", "package a\nclass Request\n"),
            (
                "/p/a/Use.kt",
                "package a\nimport okhttp3.Request\nfun f(r: Request) = 1\nval g = Request()\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/a/Use.kt", "Request", 2), "-", "a parameter type");
        assert_eq!(
            at(&r, "/p/a/Use.kt", "Request", 3),
            "-",
            "a constructor call"
        );
    }

    #[test]
    fn a_private_declaration_is_seen_only_in_its_own_file() {
        let (i, t) = project(&[
            (
                "/p/A.kt",
                "package a\nprivate val tag = \"A\"\nprivate fun Int.twice() = this * 2\nfun a() = tag + 1.twice()\n",
            ),
            (
                "/p/B.kt",
                "package a\nprivate val tag = \"B\"\nfun b() = tag + 2.twice()\n",
            ),
            ("/p/m/src/main/I.kt", "package a\ninternal class Inner\n"),
            ("/p/m/src/test/T.kt", "package a\nval t = Inner()\n"),
            ("/p/n/src/main/N.kt", "package a\nval n = Inner()\n"),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/B.kt", "tag", 2), "/p/B.kt:2");
        assert_eq!(at(&r, "/p/A.kt", "tag", 2), "/p/A.kt:2");
        assert_eq!(at(&r, "/p/B.kt", "twice", 1), "-", "A's private extension");
        assert_eq!(
            usages_of(&r, "/p/A.kt", "tag", 2, &["/p/A.kt", "/p/B.kt"]),
            ["/p/A.kt:4"]
        );
        assert_eq!(
            at(&r, "/p/m/src/test/T.kt", "Inner", 1),
            "/p/m/src/main/I.kt:2",
            "internal: the same module"
        );
        assert_eq!(
            at(&r, "/p/n/src/main/N.kt", "Inner", 1),
            "-",
            "another module"
        );
    }

    #[test]
    fn a_call_on_an_unknown_receiver_is_not_the_projects_only_member_of_that_name() {
        let (i, t) = project(&[
            (
                "/p/Repo.kt",
                "package a\nclass Repo {\n    fun execute() = 1\n}\n",
            ),
            (
                "/p/Use.kt",
                "package a\nimport okhttp3.OkHttpClient\nfun f(c: OkHttpClient) = c.newCall().execute()\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/Use.kt", "execute", 1), "-");
    }

    #[test]
    fn a_graph_cut_short_by_a_new_index_reads_only_the_new_projects_files() {
        let (old, mut t) = project(&[
            (
                "/old/src/main/java/a/A.kt",
                "package a\nclass A @Inject constructor()\n",
            ),
            (
                "/old/src/main/java/a/C.kt",
                "package a\nclass C @Inject constructor()\n",
            ),
        ]);
        let shared = crate::index::Shared::default();
        shared.set(old);
        shared.settle();
        let mut g = HiltGraph::default();
        // one file read, then cut short (typing, or another project opening)
        assert!(!g.refresh(&Resolver::new(&shared.read(), &t), &|| true));
        let (new, more) = project(&[(
            "/new/src/main/java/b/D.kt",
            "package b\nclass D @Inject constructor()\n",
        )]);
        t.open.extend(more.open);
        shared.set(new);
        shared.settle();
        let index = shared.read();
        let r = Resolver::new(&index, &t);
        while !g.refresh(&r, &|| false) {}
        let files: Vec<&PathBuf> = g.files.keys().collect();
        assert_eq!(files, [Path::new("/new/src/main/java/b/D.kt")]);
    }

    #[test]
    fn hilt_qualifier_arguments_compare_like_dagger() {
        let (i, t) = project(&[
            (
                "/p/src/main/java/a/Mod.kt",
                "package a\n@Module\nobject Mod {\n    @Provides @Named(value = \"io\") fun io(): String = \"\"\n}\n",
            ),
            (
                "/p/src/main/java/a/Holder.kt",
                "package a\nclass Holder @Inject constructor(\n    @Named(\"io\") val v: String,\n)\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        let g = graph(&r);
        assert_eq!(
            providers(&r, &g, "/p/src/main/java/a/Holder.kt", 3, Some(0)),
            ["/p/src/main/java/a/Mod.kt:4"]
        );
    }

    #[test]
    fn hilt_sites_follow_a_type_that_moves_package_or_becomes_a_qualifier() {
        let (q, m, h) = (
            "/p/src/main/java/a/Io.kt",
            "/p/src/main/java/a/Mod.kt",
            "/p/src/main/java/a/Holder.kt",
        );
        let (foo, user) = ("/p/src/main/java/b/Foo.kt", "/p/src/main/java/a/User.kt");
        let (mut i, mut t) = project(&[
            (q, "package a\nannotation class Io\n"),
            (
                m,
                "package a\n@Module\nobject Mod {\n    @Provides @Io fun io(): String = \"\"\n    @Provides fun other(): Long = 1\n}\n",
            ),
            (
                h,
                "package a\nclass Holder @Inject constructor(\n    @Io val v: String,\n)\n",
            ),
            (foo, "package c\nclass Foo @Inject constructor()\n"),
            (
                user,
                "package a\nimport b.Foo\nclass User @Inject constructor(\n    val f: Foo,\n)\n",
            ),
        ]);
        let mut g = graph(&Resolver::new(&i, &t));
        {
            let r = Resolver::new(&i, &t);
            assert_eq!(providers(&r, &g, h, 3, Some(0)), [format!("{m}:4")]);
            assert!(
                providers(&r, &g, user, 4, Some(0)).is_empty(),
                "b.Foo is not there yet"
            );
        }
        let edit = |i: &mut Index, t: &mut Texts, p: &str, text: &str| {
            i.update(Path::new(p), text);
            t.open.insert(PathBuf::from(p), Arc::from(text));
        };
        // `Io` becomes a qualifier: the module's key and the holder's change, neither file did
        edit(
            &mut i,
            &mut t,
            q,
            "package a\n@Qualifier\nannotation class Io\n",
        );
        edit(
            &mut i,
            &mut t,
            m,
            "package a\n@Module\nobject Mod {\n    @Provides @Io fun io(): String = \"\"\n    @Provides fun other(): String = \"\"\n}\n",
        );
        // Foo moves to the package the user imports
        edit(
            &mut i,
            &mut t,
            foo,
            "package b\nclass Foo @Inject constructor()\n",
        );
        let r = Resolver::new(&i, &t);
        while !g.refresh(&r, &|| false) {}
        assert_eq!(
            providers(&r, &g, h, 3, Some(0)),
            [format!("{m}:4")],
            "only the @Io one"
        );
        assert_eq!(providers(&r, &g, user, 4, Some(0)), [format!("{foo}:2")]);
    }

    #[test]
    fn a_file_read_ahead_is_taken_from_memory_once() {
        let dir = std::env::temp_dir().join(format!("droid-lite-ahead-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("A.kt");
        std::fs::write(&p, "class A\n").unwrap();
        let t = Texts::default();
        t.read_ahead([p.as_path()]);
        std::fs::write(&p, "class B\n").unwrap();
        assert_eq!(
            t.read(&p).as_deref(),
            Some("class A\n"),
            "what was read ahead"
        );
        assert_eq!(
            t.read(&p).as_deref(),
            Some("class B\n"),
            "then the disk again"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn enum_entries_give_lambda_parameters_their_type() {
        let (i, t) = project(&[
            (
                "/p/E.kt",
                "package a\nenum class E(val id: String) { A(\"a\") }\nenum class F { B }\nfun E.nav() = 1\nfun F.nav() = 2\n",
            ),
            (
                "/p/T.kt",
                "package a\nfun t() {\n    E.entries.forEach { x -> x.nav() }\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/T.kt", "nav", 1), "/p/E.kt:4");
    }

    #[test]
    fn an_equality_inside_call_arguments_is_not_a_named_argument() {
        let (i, t) = project(&[
            (
                "/p/B.kt",
                "package a\nclass Box(val x: Int)\nfun check(b: Boolean) {}\n",
            ),
            (
                "/p/U.kt",
                "package a\nfun f(x: Int, y: Int) {\n    Box(x == y)\n    check(1, x == y)\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/U.kt", "x", 2), "local", "`Box(x == y)`");
        assert_eq!(at(&r, "/p/U.kt", "x", 3), "local", "`check(1, x == y)`");
    }

    #[test]
    fn a_comparison_argument_picks_the_boolean_overload() {
        let (i, t) = project(&[(
            "/p/P.kt",
            "package a
fun pick(b: Boolean) = 1
fun pick(s: Int) = 2
fun f(x: Int, y: Int) {
    pick(x == y)
    pick(x != y)
}
",
        )]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/P.kt", "pick", 3), "/p/P.kt:2", "`==`");
        assert_eq!(at(&r, "/p/P.kt", "pick", 4), "/p/P.kt:2", "`!=`");
    }

    #[test]
    fn a_plain_constructor_parameter_is_seen_by_initializers_but_not_by_member_functions() {
        let (i, t) = project(&[(
            "/p/A.kt",
            "package a\nclass A(name: String) {\n    val name = name.trim()\n    init { println(name) }\n    fun f() = name\n    fun g(): String { return name }\n}\n",
        )]);
        let r = Resolver::new(&i, &t);
        assert_eq!(
            at(&r, "/p/A.kt", "name", 3),
            "local",
            "a property initializer"
        );
        assert_eq!(at(&r, "/p/A.kt", "name", 4), "local", "an init block");
        assert_eq!(
            at(&r, "/p/A.kt", "name", 5),
            "/p/A.kt:3",
            "an expression body"
        );
        assert_eq!(at(&r, "/p/A.kt", "name", 6), "/p/A.kt:3", "a block body");
    }

    #[test]
    fn a_member_of_subtypes_needs_an_is_check_when_more_than_one_subtype_has_it() {
        let (i, t) = project(&[(
            "/p/S.kt",
            "package a\nsealed class State {\n    object Loading : State() { val message = \"wait\" }\n    class Error(val message: String) : State()\n}\nfun f(state: State) {\n    state.message\n    if (state is Error) state.message\n}\n",
        )]);
        let r = Resolver::new(&i, &t);
        assert_eq!(
            at(&r, "/p/S.kt", "message", 3),
            "-",
            "no `is`: either subtype"
        );
        assert_eq!(
            at(&r, "/p/S.kt", "message", 4),
            "/p/S.kt:4",
            "after `is Error`"
        );
        let (i, t) = project(&[(
            "/p/S.kt",
            "package a
sealed class State {
    object Loading : State() { val message = \"wait\" }
    class Error(val message: String) : State()
}
fun f(state: State, other: State) {
    when (state) {
        is Loading -> state.message
        is Error -> state.message
    }
    if (other is Error) state.message
}
",
        )]);
        let r = Resolver::new(&i, &t);
        assert_eq!(
            at(&r, "/p/S.kt", "message", 3),
            "/p/S.kt:3",
            "`is Loading ->`"
        );
        assert_eq!(
            at(&r, "/p/S.kt", "message", 4),
            "/p/S.kt:4",
            "`is Error ->`"
        );
        assert_eq!(at(&r, "/p/S.kt", "message", 5), "-", "`other is Error`");
    }

    #[test]
    fn a_class_type_parameter_has_the_members_of_its_bound() {
        let (i, t) = project(&[(
            "/p/B.kt",
            "package a\ninterface UiState { val items: List<String> }\nclass Other(val items: Int)\nabstract class Base<S : UiState>(val o: Other) {\n    abstract val state: S\n    fun f() = state.items\n    fun g(s: S) = s.items\n}\n",
        )]);
        let r = Resolver::new(&i, &t);
        assert_eq!(
            at(&r, "/p/B.kt", "items", 3),
            "/p/B.kt:2",
            "a property of type S"
        );
        assert_eq!(
            at(&r, "/p/B.kt", "items", 4),
            "/p/B.kt:2",
            "a parameter of type S"
        );
    }

    #[test]
    fn it_comes_from_the_nearest_lambda_that_has_it() {
        let (i, t) = project(&[
            (
                "/p/I.kt",
                "package a\nclass Item(val ok: Boolean, val name: String)\nclass Box(val name: String)\nfun Box.edit(block: Box.() -> Unit) {}\n",
            ),
            (
                "/p/U.kt",
                "package a\nfun f(list: List<Item>, out: MutableList<Box>, box: Box) {\n    list.forEach { if (it.ok) { it.name } }\n    list.forEach { out.apply { it.name } }\n    list.forEach { with(box) { it.name } }\n    list.forEach { box.edit { it.name } }\n    list.forEach { for (b in out) { it.name } }\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        for n in 1..=5 {
            assert_eq!(at(&r, "/p/U.kt", "name", n), "/p/I.kt:2", "use {n}");
        }
    }

    #[test]
    fn a_long_chain_of_properties_resolves_each_link_once() {
        let (i, t) = project(&[(
            "/p/N.kt",
            "package a\nclass Node(val next: Node)\nfun f(n: Node) = n.next.next.next.next.next.next.next.next.next.next\n",
        )]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/N.kt", "next", 11), "/p/N.kt:2");
        let work = r.c.resolved.get();
        assert!(work < 100, "{work} names resolved for 10 links");
    }

    #[test]
    fn a_type_cut_short_by_the_depth_guard_is_worked_out_again() {
        let (i, t) = project(&[(
            "/p/A.kt",
            "package a\nclass Item(val name: String)\nclass Other(val name: String)\nval item = Item(\"x\")\nfun f() = item.name\n",
        )]);
        let r = Resolver::new(&i, &t);
        let f = r.file(Path::new("/p/A.kt")).unwrap();
        let item = f
            .syms
            .decls
            .iter()
            .find(|d| d.name == "item")
            .unwrap()
            .offset;
        let item = (PathBuf::from("/p/A.kt"), item);
        *r.c.depth.borrow_mut() = 25;
        assert_eq!(r.type_of_decl(&item), None, "cut short");
        *r.c.depth.borrow_mut() = 0;
        assert_eq!(at(&r, "/p/A.kt", "name", 3), "/p/A.kt:2");
    }

    #[test]
    fn destructured_lambda_parameters_and_map_entries_get_their_component_types() {
        let (i, t) = project(&[
            (
                "/p/K.kt",
                "package a\nclass K(val kk: Int)\nclass K2(val kk: Int)\nclass V(val vv: Int)\nclass V2(val vv: Int)\n",
            ),
            (
                "/p/U.kt",
                "package a\nfun f(m: Map<K, V>, p: Pair<K, V>, k2: K2, v2: V2) {\n    m.forEach { (k, v) -> k.kk; v.vv }\n    m.filter { it.value.vv > 0 }\n    m.forEach { k, v -> k.kk }\n    val (a, b) = p\n    a.kk\n    for ((c, d) in m) { d.vv }\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/U.kt", "kk", 1), "/p/K.kt:2", "`(k, v) ->` key");
        assert_eq!(at(&r, "/p/U.kt", "vv", 1), "/p/K.kt:4", "`(k, v) ->` value");
        assert_eq!(at(&r, "/p/U.kt", "vv", 2), "/p/K.kt:4", "`it` is an entry");
        assert_eq!(at(&r, "/p/U.kt", "kk", 2), "/p/K.kt:2", "`k, v ->` key");
        assert_eq!(at(&r, "/p/U.kt", "kk", 3), "/p/K.kt:2", "`val (a, b)`");
        assert_eq!(
            at(&r, "/p/U.kt", "vv", 3),
            "/p/K.kt:4",
            "`for ((c, d) in m)`"
        );
    }

    #[test]
    fn type_arguments_and_kotlin_varargs_tell_overloads_apart() {
        let (i, t) = project(&[(
            "/p/O.kt",
            "package a\nfun <T> make(x: Int): T = TODO()\nfun <T> make(x: String): T = TODO()\nfun put(a: String) {}\nfun put(a: String, vararg more: String) {}\nfun use() {\n    make<Any>(1)\n    put(\"a\", \"b\", \"c\")\n    put(\"a\")\n}\n",
        )]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/O.kt", "make", 3), "/p/O.kt:2", "`make<Any>(1)`");
        assert_eq!(at(&r, "/p/O.kt", "put", 3), "/p/O.kt:5", "three arguments");
        assert_eq!(at(&r, "/p/O.kt", "put", 4), "/p/O.kt:4", "no vararg needed");
    }

    #[test]
    fn an_override_of_two_supertypes_counts_for_both() {
        let (i, t) = project(&[(
            "/p/C.kt",
            "package a\ninterface A { fun foo() }\ninterface B { fun foo() }\nclass C : A, B { override fun foo() {} }\nfun use(c: C) { c.foo() }\n",
        )]);
        let r = Resolver::new(&i, &t);
        let all = ["/p/C.kt"];
        assert_eq!(usages_of(&r, "/p/C.kt", "foo", 2, &all), ["/p/C.kt:5"]);
        assert_eq!(usages_of(&r, "/p/C.kt", "foo", 3, &all), ["/p/C.kt:5"]);
    }

    #[test]
    fn an_extension_on_a_companion_is_called_on_the_class() {
        let (i, t) = project(&[(
            "/p/F.kt",
            "package a\nclass Foo {\n    companion object\n}\nfun Foo.Companion.create() = Foo()\nfun use() = Foo.create()\n",
        )]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/F.kt", "create", 2), "/p/F.kt:5");
    }

    #[test]
    fn a_dsl_lambda_receiver_comes_before_the_enclosing_class() {
        let (i, t) = project(&[
            (
                "/p/H.kt",
                "package a\nclass HtmlBuilder {\n    fun title(s: String) {}\n}\nfun html(b: HtmlBuilder.() -> Unit) {}\n",
            ),
            (
                "/p/S.kt",
                "package a\nclass Screen {\n    fun title(s: String) {}\n    fun append(s: String) {}\n    fun item(f: () -> Unit) {}\n    fun add(x: Int) {}\n    fun build() = html { title(\"x\") }\n    fun text() = buildString { append(\"y\") }\n    fun list() { LazyColumn { item { } } }\n    fun nums() = buildList { add(1) }\n    fun dsl() { unknownDsl { title(\"u\") } }\n    fun work() { launch { title(\"z\") } }\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(
            at(&r, "/p/S.kt", "title", 2),
            "/p/H.kt:3",
            "the T of `T.() -> R`"
        );
        assert_eq!(at(&r, "/p/S.kt", "append", 2), "-", "StringBuilder.append");
        assert_eq!(at(&r, "/p/S.kt", "item", 2), "-", "LazyListScope.item");
        assert_eq!(at(&r, "/p/S.kt", "add", 2), "-", "MutableList.add");
        assert_eq!(
            at(&r, "/p/S.kt", "title", 3),
            "-",
            "a library call not known here may give a receiver whose `title` wins"
        );
        assert_eq!(
            at(&r, "/p/S.kt", "title", 4),
            "/p/S.kt:3",
            "launch keeps the class"
        );
    }

    #[test]
    fn it_inside_a_receiver_lambda_of_a_library_call_is_the_outer_lambdas() {
        let (i, t) = project(&[(
            "/p/S.kt",
            "package a\nclass Item(val name: String)\nclass Other(val name: String)\nfun f(items: List<Item>, scope: Scope) {\n    items.forEach { scope.launch { it.name } }\n    items.forEach { remember { it.name } }\n    items.forEach { Column { it.name } }\n}\n",
        )]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/S.kt", "name", 3), "/p/S.kt:2", "launch");
        assert_eq!(at(&r, "/p/S.kt", "name", 4), "/p/S.kt:2", "remember");
        assert_eq!(at(&r, "/p/S.kt", "name", 5), "/p/S.kt:2", "Column");
    }

    #[test]
    fn a_where_clause_bound_types_a_type_parameter() {
        let (i, t) = project(&[(
            "/p/S.kt",
            "package a\ninterface Named {\n    val label: String\n}\nfun <T> show(x: T) where T : Named = x.label\nclass Box<T>(val v: T) where T : Named {\n    fun l() = v.label\n}\nclass Other(val label: String)\n",
        )]);
        let r = Resolver::new(&i, &t);
        assert_eq!(
            at(&r, "/p/S.kt", "label", 2),
            "/p/S.kt:3",
            "a fun's where clause"
        );
        assert_eq!(
            at(&r, "/p/S.kt", "label", 3),
            "/p/S.kt:3",
            "a class's where clause"
        );
    }

    /// kotlinc 2.x on:
    /// ```text
    /// class Pipeline { fun stage(s: String) = println("Pipeline.stage") }
    /// fun run(block: Pipeline.() -> Unit) = Pipeline().block()
    /// fun let(block: (Pipeline) -> Unit) = block(Pipeline())
    /// class Other { fun stage(s: String) = println("Other.stage") }
    /// class Job { fun stage(s: String) = println("Job.stage")
    ///     fun go() = run { stage("a") }; fun go3() = let { it.stage("let") } }
    /// fun Other.go2() = run { stage("ext fun") }
    /// fun main() { Job().go(); Other().go2(); with(Other()) { run { stage("with") } }
    ///     Job().go3(); run { stage("top") }; let { it.stage("top let") } }
    /// ```
    /// prints Job.stage, Other.stage, Other.stage, Job.stage, Pipeline.stage, Pipeline.stage:
    /// with an implicit receiver the library's `T.run` / `T.let` wins.
    #[test]
    fn a_library_scope_function_beats_a_top_level_project_one_with_a_receiver_like_kotlinc() {
        let (i, t) = project(&[(
            "/p/P.kt",
            "package a\nclass Pipeline {\n    fun stage(s: String) {}\n}\nfun run(block: Pipeline.() -> Unit) {}\nfun let(block: (Pipeline) -> Unit) {}\nclass Other {\n    fun stage(s: String) {}\n}\nclass Job {\n    fun stage(s: String) {}\n    fun go() = run { stage(\"a\") }\n    fun go3() = let { it.stage(\"let\") }\n}\nfun Other.go2() = run { stage(\"ext fun\") }\nfun main() {\n    with(Other()) { run { stage(\"with\") } }\n    run { stage(\"top\") }\n    let { it.stage(\"top let\") }\n}\n",
        )]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/P.kt", "stage", 4), "/p/P.kt:11", "in a class");
        assert_eq!(
            at(&r, "/p/P.kt", "stage", 5),
            "/p/P.kt:11",
            "`let` in a class"
        );
        assert_eq!(
            at(&r, "/p/P.kt", "stage", 6),
            "/p/P.kt:8",
            "in an extension"
        );
        assert_eq!(at(&r, "/p/P.kt", "stage", 7), "/p/P.kt:8", "in `with`");
        assert_eq!(
            at(&r, "/p/P.kt", "stage", 8),
            "/p/P.kt:3",
            "no receiver: the project's"
        );
        assert_eq!(
            at(&r, "/p/P.kt", "stage", 9),
            "/p/P.kt:3",
            "`let`, no receiver"
        );
        assert_eq!(
            at(&r, "/p/P.kt", "run", 2),
            "-",
            "the call itself is the library's"
        );
        assert_eq!(at(&r, "/p/P.kt", "run", 5), "/p/P.kt:5", "no receiver");
    }

    /// kotlinc 2.x on:
    /// ```text
    /// class Head; fun Head.title(s: String) = println("Head.title")
    /// fun head(block: Head.() -> Unit) = Head().block()
    /// class Page { fun title(s: String) = println("Page.title"); fun render() = head { title("Hi") } }
    /// class H2 { fun title(s: String) = println("H2.title (member)") }
    /// fun h2(block: H2.() -> Unit) = H2().block(); fun title(s: String) = println("top-level title")
    /// fun main() { Page().render(); h2 { title("x") } }
    /// ```
    /// prints Head.title and H2.title (member): a lambda's receiver beats the class and a
    /// top-level function. A library `head` is not indexed, so its receiver is not known: the
    /// call stays unresolved instead of a guess. Library calls known to give no receiver
    /// (`measureTime`, `forEach`) keep the class.
    #[test]
    fn an_unknown_library_receiver_lambda_leaves_class_calls_unresolved_like_kotlinc() {
        let (i, t) = project(&[(
            "/p/G.kt",
            "package a\nclass Page {\n    fun title(s: String) {}\n    fun render() = createHTML().head { title(\"Hi\") }\n    fun plain() = head { title(\"Hi\") }\n    fun each(xs: List<String>) = xs.forEach { title(it) }\n    fun timed() = measureTime { title(\"t\") }\n    fun m() = head { mark() }\n    fun n() = mark()\n}\nfun Page.ext() = head { title(\"e\") }\nfun Page.mark() {}\n",
        )]);
        let r = Resolver::new(&i, &t);
        assert_eq!(
            at(&r, "/p/G.kt", "title", 2),
            "-",
            "`createHTML().head {{ }}`"
        );
        assert_eq!(at(&r, "/p/G.kt", "title", 3), "-", "`head {{ }}`");
        assert_eq!(at(&r, "/p/G.kt", "title", 4), "/p/G.kt:3", "forEach");
        assert_eq!(at(&r, "/p/G.kt", "title", 5), "/p/G.kt:3", "measureTime");
        assert_eq!(
            at(&r, "/p/G.kt", "title", 6),
            "-",
            "an extension's receiver"
        );
        assert_eq!(
            at(&r, "/p/G.kt", "mark", 1),
            "-",
            "an extension on the class"
        );
        assert_eq!(
            at(&r, "/p/G.kt", "mark", 2),
            "/p/G.kt:12",
            "outside the lambda"
        );
    }

    /// Find usages lists a call in a library lambda whose receiver is not known when the name
    /// would mean the target without the lambda; a jump from it has no answer, asked before or
    /// after. A known receiver's own member is never listed. `this.note()` and `s.go()` (a
    /// project's own `lazy`) meet the unknown lambda only in the type of their receiver.
    #[test]
    fn find_usages_lists_a_call_in_an_unknown_library_lambda_and_a_jump_does_not_take_it() {
        let src = "package a\nclass Page {\n    fun title(s: String) {}\n    fun append(s: String) {}\n    val id = \"\"\n    fun a() = head { title(\"Hi\") }\n    fun b() = head { top(id) }\n    fun c() = buildString { append(\"x\") }\n    fun d() = append(\"y\")\n    fun e() = head { val kept = make()\n        show(kept)\n        kept.go() }\n    fun show(s: String) {}\n    fun show(m: Made) {}\n}\nfun top(s: String) {}\nclass Made {\n    fun go() {}\n}\nfun make() = Made()\nclass Part {\n    fun note() {}\n}\nfun part(b: Part.() -> Unit) {}\nfun f() = head { part { note() } }\nclass Other {\n    fun go() {}\n    fun note() {}\n}\nfun g() = head { part { this.note() } }\nfun <T> lazy(b: Html.() -> T): Lazy<T> = TODO()\nclass Late {\n    val s by lazy { make() }\n    fun u() = s.go()\n}\n";
        let (i, t) = project(&[("/p/L.kt", src)]);
        let all = ["/p/L.kt"];
        let jumps = |r: &Resolver| {
            [("title", 2), ("top", 1), ("id", 2), ("make", 1), ("go", 1), ("note", 2), ("note", 4), ("go", 4)]
                .map(|(n, k)| at(r, "/p/L.kt", n, k))
        };
        let uses = |r: &Resolver| {
            [("title", 3), ("append", 4), ("id", 5), ("top", 16), ("make", 20), ("note", 22), ("go", 18)]
                .map(|(n, line)| usages_of(r, "/p/L.kt", n, line, &all))
        };
        let listed: [&[usize]; 7] = [&[6], &[9], &[7], &[7], &[10, 33], &[25, 30], &[12, 34]];
        let listed = listed.map(|v| v.iter().map(|l| format!("/p/L.kt:{l}")).collect::<Vec<_>>());
        let first = Resolver::new(&i, &t);
        let before = jumps(&first);
        assert_eq!(before, ["-"; 8], "a jump takes no library lambda's name");
        assert_eq!(uses(&first), listed, "after the jumps");
        let second = Resolver::new(&i, &t);
        assert_eq!(uses(&second), listed, "before the jumps");
        // which `show` it is comes from the type of `kept`, made in that lambda too
        assert_eq!(usages_of(&second, "/p/L.kt", "show", 14, &all), ["/p/L.kt:11"]);
        assert!(usages_of(&second, "/p/L.kt", "show", 13, &all).is_empty());
        assert_eq!(jumps(&second), before, "the search changes no jump");
    }

    #[test]
    fn find_usages_asks_once_about_a_name_that_meets_no_unknown_lambda() {
        let src = "package a\nclass Page {\n    fun title(s: String) {}\n}\nclass Tab {\n    fun title(s: String) {}\n}\nfun a() = away().title(\"Hi\")\n";
        let (i, t) = project(&[("/p/O.kt", src)]);
        let jump = Resolver::new(&i, &t);
        assert_eq!(at(&jump, "/p/O.kt", "title", 3), "-");
        let search = Resolver::new(&i, &t);
        assert!(usages_of(&search, "/p/O.kt", "title", 3, &["/p/O.kt"]).is_empty());
        assert_eq!(search.c.resolved.get(), jump.c.resolved.get());
    }

    /// kotlinc 2.x on:
    /// ```text
    /// fun stage(s: String) = println("top-level stage")
    /// class Job { fun go() = stage("x") }
    /// fun Job.stage(s: String) = println("extension Job.stage")
    /// ```
    /// prints "extension Job.stage": an extension on the implicit receiver beats a top-level
    /// function.
    #[test]
    fn an_extension_on_the_implicit_receiver_beats_a_top_level_function_like_kotlinc() {
        let (i, t) = project(&[(
            "/p/E.kt",
            "package a\nfun stage(s: String) {}\nclass Job {\n    fun go() = stage(\"x\")\n}\nfun Job.stage(s: String) {}\nfun main() = stage(\"y\")\n",
        )]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/E.kt", "stage", 2), "/p/E.kt:6", "in the class");
        assert_eq!(at(&r, "/p/E.kt", "stage", 4), "/p/E.kt:2", "no receiver");
    }

    /// kotlinc 2.x on:
    /// ```text
    /// class Html { fun title(s: String) = println("Html.title") }
    /// typealias Multi =
    ///     Html.() -> Unit
    /// typealias Gen<T> = T.() -> Unit
    /// typealias Base = Html.() -> Unit; typealias Alias2 = Base
    /// typealias Plain = Html.() -> Unit
    /// fun pMulti(h: Html, b: Multi) = h.b(); fun pGen(h: Html, b: Gen<Html>) = h.b()
    /// fun pAlias2(h: Html, b: Alias2) = h.b(); fun pAnn(h: Html, b: @Composable Plain) = h.b()
    /// class Site { fun title(s: String) = println("Site.title")
    ///     fun go() { pMulti(Html()) { title("x") }; pGen(Html()) { title("x") }
    ///         pAlias2(Html()) { title("x") }; pAnn(Html()) { title("x") } } }
    /// ```
    /// prints Html.title four times (`@Composable` a local `@Target(TYPE)` annotation).
    #[test]
    fn typealiased_receiver_lambdas_keep_their_receiver_like_kotlinc() {
        let (i, t) = project(&[
            (
                "/p/H.kt",
                "package a\nclass Html {\n    fun title(s: String) {}\n}\ntypealias Multi =\n    Html.() -> Unit\ntypealias Gen<T> = T.() -> Unit\ntypealias Base = Html.() -> Unit\ntypealias Alias2 = Base\ntypealias Plain = Html.() -> Unit\nfun pMulti(h: Html, b: Multi) {}\nfun pGen(h: Html, b: Gen<Html>) {}\nfun pAlias2(h: Html, b: Alias2) {}\nfun pAnn(h: Html, b: @Composable Plain) {}\n",
            ),
            (
                "/p/S.kt",
                "package a\nclass Site {\n    fun title(s: String) {}\n    fun a() = pMulti(Html()) { title(\"x\") }\n    fun b() = pGen(Html()) { title(\"x\") }\n    fun c() = pAlias2(Html()) { title(\"x\") }\n    fun d() = pAnn(Html()) { title(\"x\") }\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(
            at(&r, "/p/S.kt", "title", 2),
            "/p/H.kt:3",
            "a multi-line alias"
        );
        assert_eq!(
            at(&r, "/p/S.kt", "title", 3),
            "/p/H.kt:3",
            "a generic alias"
        );
        assert_eq!(
            at(&r, "/p/S.kt", "title", 4),
            "/p/H.kt:3",
            "an alias of an alias"
        );
        assert_eq!(
            at(&r, "/p/S.kt", "title", 5),
            "/p/H.kt:3",
            "an annotated alias"
        );
    }

    /// kotlinc 2.x on:
    /// ```text
    /// class Foo; class Item(val x: String)
    /// fun Foo.map(b: () -> Unit) { println("Foo.map"); b() }
    /// fun main() { println(listOf(Item("a")).map { it.x }); Foo().map { println("no it") } }
    /// ```
    /// prints [a], Foo.map, no it: on a list `map` is the library's and `it` is the element.
    #[test]
    fn a_project_extension_named_map_does_not_type_a_lists_it_like_kotlinc() {
        let (i, t) = project(&[(
            "/p/M.kt",
            "package a\nclass Foo\nclass Item(val x: String)\nfun Foo.map(b: () -> Unit) {}\nfun main(list: List<Item>) {\n    list.map { it.x }\n    Foo().map { }\n}\n",
        )]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/M.kt", "map", 2), "-", "the library's map");
        assert_eq!(
            at(&r, "/p/M.kt", "x", 2),
            "/p/M.kt:3",
            "`it` is the element"
        );
        assert_eq!(at(&r, "/p/M.kt", "map", 3), "/p/M.kt:4", "Foo().map");
    }

    #[test]
    fn a_nullable_aliased_or_parameter_taking_receiver_lambda_keeps_its_receiver() {
        let (i, t) = project(&[
            (
                "/p/H.kt",
                "package a\nclass HtmlBuilder {\n    fun title(s: String) {}\n}\ntypealias B = HtmlBuilder.() -> Unit\nfun html(b: (HtmlBuilder.() -> Unit)? = null) {}\nfun page(b: B) {}\nfun table(b: HtmlBuilder.(Int) -> Unit) {}\nfun plain(b: (() -> Unit)?) {}\n",
            ),
            (
                "/p/S.kt",
                "package a\nclass Item(val name: String)\nclass Screen {\n    fun title(s: String) {}\n    fun a() = html { title(\"1\") }\n    fun b() = page { title(\"2\") }\n    fun c() = table { title(\"3\") }\n    fun d() = table { it.inc() }\n    fun e(items: List<Item>) = items.forEach { plain { it.name } }\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/S.kt", "title", 2), "/p/H.kt:3", "`(T.() -> R)?`");
        assert_eq!(at(&r, "/p/S.kt", "title", 3), "/p/H.kt:3", "a typealias");
        assert_eq!(at(&r, "/p/S.kt", "title", 4), "/p/H.kt:3", "`T.(Int) -> R`");
        let s = r.file(Path::new("/p/S.kt")).unwrap();
        let it = s.tok_at(s.text.find("it.inc").unwrap()).unwrap();
        assert_eq!(
            r.it_type(&s, it),
            Some(Ty::Lib("Int".into(), Vec::new())),
            "`T.(Int)` gives an `it`"
        );
        assert_eq!(
            at(&r, "/p/S.kt", "name", 2),
            "/p/S.kt:2",
            "`(() -> Unit)?` gives no `it`: the outer lambda's"
        );
    }

    #[test]
    fn a_plain_library_lambda_keeps_the_class_and_an_unknown_receiver_hides_it() {
        let (i, t) = project(&[(
            "/p/R.kt",
            "package a\nfun scoped(b: Remote.() -> Unit) {}\nclass Repo {\n    fun load() = 1\n    fun t() = measureTime { load() }\n    fun u() = trace(\"x\") { load() }\n    fun v() = scoped { load() }\n}\n",
        )]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/R.kt", "load", 2), "/p/R.kt:4", "measureTime");
        assert_eq!(at(&r, "/p/R.kt", "load", 3), "/p/R.kt:4", "trace(\"x\")");
        assert_eq!(
            at(&r, "/p/R.kt", "load", 4),
            "-",
            "a receiver whose members are not known"
        );
    }

    #[test]
    fn every_where_clause_bound_of_a_type_parameter_counts() {
        let (i, t) = project(&[(
            "/p/W.kt",
            "package a\ninterface Named {\n    val label: String\n}\ninterface Sized {\n    val size: Int\n}\nfun <T> show(x: T) where T : Named, T : Sized = x.label + x.size\n",
        )]);
        let r = Resolver::new(&i, &t);
        assert_eq!(
            at(&r, "/p/W.kt", "label", 2),
            "/p/W.kt:3",
            "the first bound"
        );
        assert_eq!(
            at(&r, "/p/W.kt", "size", 2),
            "/p/W.kt:6",
            "the second bound"
        );
    }

    #[test]
    fn usages_in_a_text_newer_than_the_one_read_have_offsets_in_that_text() {
        let (i, t) = project(&[
            ("/p/A.kt", "package a\nclass A { fun go() = 1 }\n"),
            ("/p/U.kt", "package a\nfun f(a: A) = a.go()\n"),
        ]);
        let r = Resolver::new(&i, &t);
        let go = r.file(Path::new("/p/A.kt")).unwrap();
        let go = (PathBuf::from("/p/A.kt"), go.text.find("go").unwrap());
        r.file(Path::new("/p/U.kt")).unwrap();
        let newer: Arc<str> = Arc::from("package a\n\n// moved down\nfun f(a: A) = a.go()\n");
        let found = r.usages_in(&[go], Path::new("/p/U.kt"), &newer);
        let names: Vec<&str> = found.iter().map(|(_, o)| &newer[*o..*o + 2]).collect();
        assert_eq!(names, ["go"]);
    }

    /// kotlinc 2.x on:
    /// ```text
    /// class A { fun foo() = "A.foo" }
    /// class B { fun foo() = "B.foo"
    ///   fun f(a: A) = listOf("runCatching:" + a.runCatching { foo() }.getOrNull(), "apply:" + a.apply { println("apply:" + foo()) }.let { "" },
    ///     "run:" + a.run { foo() }, "let:" + a.let { foo() }, "also:" + a.also { println("also:" + foo()) }.let { "" },
    ///     "takeIf:" + a.takeIf { println("takeIf:" + foo()); true }.let { "" }, "with:" + with(a) { foo() }, "plainRunCatching:" + runCatching { foo() }.getOrNull()) }
    /// class Lib { fun show() = "Lib.show" }
    /// class Page { fun show() = "Page.show"; fun viaNull(l: Lib?) = l?.runCatching { show() }?.getOrNull() }
    /// ```
    /// prints apply:A.foo, also:B.foo, takeIf:B.foo, runCatching:A.foo, run:A.foo, let:B.foo,
    /// with:A.foo, plainRunCatching:B.foo, and Lib.show for `?.runCatching`: `x.runCatching { }`
    /// gives its lambda `x` as `this`, like `x.run { }` and `x.apply { }`.
    #[test]
    fn a_dotted_run_catching_gives_its_lambda_the_receiver_like_kotlinc() {
        let (i, t) = project(&[(
            "/p/R.kt",
            "package a\nclass A {\n    fun foo() {}\n}\nclass B {\n    fun foo() {}\n    fun f(a: A) = a.runCatching { foo() }\n    fun g(a: A?) = a?.runCatching { foo() }\n    fun h(a: A) = a.let { foo() }\n    fun i() = runCatching { foo() }\n}\n",
        )]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/R.kt", "foo", 3), "/p/R.kt:3", "a.runCatching");
        assert_eq!(at(&r, "/p/R.kt", "foo", 4), "/p/R.kt:3", "a?.runCatching");
        assert_eq!(at(&r, "/p/R.kt", "foo", 5), "/p/R.kt:6", "a.let");
        assert_eq!(at(&r, "/p/R.kt", "foo", 6), "/p/R.kt:6", "no receiver");
    }

    /// kotlinc 2.x on:
    /// ```text
    /// class Pipeline { fun stage(s: String) = "Pipeline.stage" }
    /// fun runCatching(block: Pipeline.() -> String) = Pipeline().block()
    /// class Job { fun stage(s: String) = "Job.stage"; fun go() = runCatching { stage("a") } }
    /// fun main() { println(Job().go()); println(runCatching { stage("top") }) }
    /// ```
    /// prints Success(Job.stage) and Pipeline.stage: with an implicit receiver the library's
    /// `T.runCatching` beats a top-level project function of that name.
    #[test]
    fn the_library_run_catching_beats_a_top_level_project_one_with_a_receiver_like_kotlinc() {
        let (i, t) = project(&[(
            "/p/P.kt",
            "package a\nclass Pipeline {\n    fun stage(s: String) {}\n}\nfun runCatching(block: Pipeline.() -> Unit) {}\nclass Job {\n    fun stage(s: String) {}\n    fun go() = runCatching { stage(\"a\") }\n}\nfun main() = runCatching { stage(\"top\") }\n",
        )]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/P.kt", "stage", 3), "/p/P.kt:7", "in a class");
        assert_eq!(at(&r, "/p/P.kt", "runCatching", 2), "-", "the library's");
        assert_eq!(at(&r, "/p/P.kt", "stage", 4), "/p/P.kt:3", "no receiver");
        assert_eq!(at(&r, "/p/P.kt", "runCatching", 3), "/p/P.kt:5");
    }

    /// kotlinc 2.x on:
    /// ```text
    /// class Lib { fun show() = "Lib.show" }
    /// class Page { fun show() = "Page.show"
    ///   fun go() = "apply-show:" + Lib().run { show() }; fun viaWith(l: Lib) = with(l) { show() } }
    /// ```
    /// prints apply-show:Lib.show and Lib.show: the receiver's member beats the class's. A
    /// receiver from a library whose members are not known here (`dialog.apply { show() }`)
    /// leaves the call unresolved.
    #[test]
    fn a_scope_lambda_on_a_receiver_of_unknown_members_leaves_calls_unresolved_like_kotlinc() {
        let (i, t) = project(&[(
            "/p/D.kt",
            "package a\nclass Page {\n    fun show() {}\n    fun go(d: Dialog) = d.apply { show() }\n    fun go2(d: Dialog) = d.run { show() }\n    fun go3(d: Dialog) = with(d) { show() }\n    fun go4(d: Dialog?) = d?.runCatching { show() }\n    fun go5(p: Page) = p.apply { show() }\n}\n",
        )]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/D.kt", "show", 2), "-", "apply");
        assert_eq!(at(&r, "/p/D.kt", "show", 3), "-", "run");
        assert_eq!(at(&r, "/p/D.kt", "show", 4), "-", "with");
        assert_eq!(at(&r, "/p/D.kt", "show", 5), "-", "?.runCatching");
        assert_eq!(
            at(&r, "/p/D.kt", "show", 6),
            "/p/D.kt:3",
            "a project receiver"
        );
    }

    /// kotlinc 2.x on:
    /// ```text
    /// class Lib { fun show() = "Lib.show"; fun title(s: String) = "Lib.title"; val id = "Lib.id"
    ///     fun Item(s: String) = "Lib.Item"; val Thing = Holder("Lib.Thing"); val count = "Lib.count" }
    /// class Holder(val s: String)
    /// fun title(s: String) = "top.title"
    /// class Item(val s: String) { override fun toString() = "top.Item" }
    /// object Thing { val s = "top.Thing" }
    /// val count = "top.count"
    /// fun head(b: Lib.() -> String) = Lib().b()
    /// class Page { fun show() = "Page.show"; val id = "Page.id"
    ///   fun go() = listOf("head-title:" + head { title("x") }, "head-id:" + head { id },
    ///     "head-Item:" + head { Item("x").toString() }, "head-Thing:" + head { Thing.s },
    ///     "head-count:" + head { count }) }
    /// ```
    /// prints head-title:Lib.title, head-id:Lib.id, head-Item:Lib.Item, head-Thing:Lib.Thing,
    /// head-count:Lib.count. And on:
    /// ```text
    /// class Lib { fun Item(s: String) = "Lib.Item"; val LIMIT = "Lib.LIMIT"; val id = "Lib.id" }
    /// fun head(b: Lib.() -> String) = Lib().b()
    /// class Page {
    ///   class Item(val s: String) { override fun toString() = "Page.Item" }
    ///   companion object { const val LIMIT = "Page.LIMIT" }
    ///   fun go() = listOf("nested-ctor:" + head { Item("x").toString() }, "companion-const:" + head { LIMIT },
    ///     "type-pos:" + head { val i: Item? = null; "type ok " + (i == null) }) }
    /// ```
    /// prints nested-ctor:Lib.Item, companion-const:Lib.LIMIT, type-pos:type ok true. In a
    /// library lambda the receiver's members beat top-level functions, properties,
    /// constructors and objects, and the class's properties, nested classes and companion
    /// members. Its receiver is not known here, so each stays unresolved; a type in a type
    /// position is never a member.
    #[test]
    fn an_unknown_library_receiver_lambda_leaves_top_level_and_bare_names_unresolved_like_kotlinc()
    {
        let (i, t) = project(&[(
            "/p/H.kt",
            "package a\nfun title(s: String) {}\nval count = 1\nclass Item(val s: String)\nobject Thing {\n    val s = \"\"\n}\nclass Page {\n    val id = \"\"\n    class Nested(val s: String)\n    companion object {\n        const val LIMIT = 1\n    }\n    fun go() = head { title(\"x\") }\n    fun go2() = head { id }\n    fun go3() = head { Item(\"x\") }\n    fun go4() = head { Thing.s }\n    fun go5() = head { count }\n    fun go6() = head { Nested(\"x\") }\n    fun go7() = head { LIMIT }\n    fun go8() = head { val i: Item? = null }\n    fun go9() = head { listOf<Item>() }\n    fun out() = title(id)\n}\n",
        )]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/H.kt", "title", 2), "-", "a top-level function");
        assert_eq!(at(&r, "/p/H.kt", "id", 2), "-", "a class property read");
        assert_eq!(at(&r, "/p/H.kt", "Item", 2), "-", "a constructor");
        assert_eq!(at(&r, "/p/H.kt", "Thing", 2), "-", "an object");
        assert_eq!(at(&r, "/p/H.kt", "count", 2), "-", "a top-level property");
        assert_eq!(at(&r, "/p/H.kt", "Nested", 2), "-", "a nested class");
        assert_eq!(at(&r, "/p/H.kt", "LIMIT", 2), "-", "a companion constant");
        assert_eq!(at(&r, "/p/H.kt", "Item", 3), "/p/H.kt:4", "`x: T`");
        assert_eq!(at(&r, "/p/H.kt", "Item", 4), "/p/H.kt:4", "`listOf<T>`");
        assert_eq!(at(&r, "/p/H.kt", "title", 3), "/p/H.kt:2", "outside");
        assert_eq!(at(&r, "/p/H.kt", "id", 3), "/p/H.kt:9", "outside");
    }

    /// kotlinc 2.1.20 on stand-ins with the receivers read from the jars ([`known_lambda_call`]):
    /// ```text
    /// interface ColumnScope { fun weight(f: Float) = "Lib.ColumnScope.weight" }
    /// interface LazyItemScope { fun fillParentMaxWidth() = "Lib.LazyItemScope.fillParentMaxWidth" }
    /// object CS : ColumnScope
    /// object LIS : LazyItemScope
    /// fun Card(content: ColumnScope.() -> String) = CS.content()
    /// fun Dialog(onDismissRequest: () -> Unit, content: () -> String) = content()
    /// fun <T> items(xs: List<T>, itemContent: LazyItemScope.(item: T) -> String) =
    ///     xs.map { LIS.itemContent(it) }.joinToString()
    /// fun Header() = "top.Header"
    /// fun weight(f: Float) = "top.weight"
    /// fun fillParentMaxWidth() = "top.fillParentMaxWidth"
    /// val limit = "top.limit"
    /// object Dimens { val x = "top.Dimens.x" }
    /// class Item { companion object { const val CONST = "top.Item.CONST" } }
    /// fun main() {
    ///   println("card: " + Card { listOf(Header(), weight(1f), limit, Dimens.x, Item.CONST).joinToString() })
    ///   println("dialog: " + Dialog({}) { listOf(Header(), weight(1f), limit, Dimens.x, Item.CONST).joinToString() })
    ///   println("items: " + items(listOf("a")) { listOf(it, Header(), fillParentMaxWidth(), limit, Dimens.x,
    ///     Item.CONST).joinToString() }) }
    /// ```
    /// prints `card: top.Header, Lib.ColumnScope.weight, top.limit, top.Dimens.x, top.Item.CONST`,
    /// `dialog: top.Header, top.weight, top.limit, top.Dimens.x, top.Item.CONST` and
    /// `items: a, top.Header, Lib.LazyItemScope.fillParentMaxWidth, top.limit, top.Dimens.x,
    /// top.Item.CONST`: in a container's lambda the project's composables, objects, classes and
    /// top-level vals stay the project's; only the receiver's own members win (unresolved here).
    ///
    /// Those stand-ins made `weight` a plain member. In the jars it is an extension on
    /// `Modifier` (javap, foundation-layout-android 1.9.3: RowScope `Modifier weight(Modifier,
    /// float, boolean)`, ColumnScope the same; foundation-android 1.9.3 LazyItemScope `Modifier
    /// fillParentMaxWidth(Modifier, float)`; animation-android 1.9.3 AnimatedVisibilityScope
    /// `Transition<EnterExitState> getTransition()`, `Modifier animateEnterExit(Modifier,
    /// EnterTransition, ExitTransition, String)`; navigation-common-android 2.9.7
    /// NavDestinationBuilder `String getRoute()`, `int getId()`; navigation-compose-android
    /// 2.9.7 NavGraphBuilderKt `navigation(NavGraphBuilder, String, String, List, List,
    /// Function1)`). kotlinc 2.1.20 against those jars, with `class Top` and top-level
    /// `val transition: Top`, `val route: Top`, `val id: Top`, `fun weight(f: Float): Top`,
    /// `fun Modifier.weight(f: Float): Top`, the same two for `animateEnterExit` and
    /// `fillParentMaxWidth`, and `fun navigation(startDestination: String, route: String,
    /// builder: NavGraphBuilder.() -> Unit): Top`, compiles
    /// ```text
    /// val outside: Top = Modifier.weight(1f)
    /// AnimatedVisibility(visible = true) { val t: Transition<EnterExitState> = transition
    ///     val q: Modifier = Modifier.animateEnterExit(); val b: Top = animateEnterExit() }
    /// NavHost(nav, startDestination = "a") { val r: String? = route; val i: Int = id
    ///     val n: Unit = navigation("x", "y") { }; composable("a") { val r2: String? = route } }
    /// Button(onClick = {}) { val q: Modifier = Modifier.weight(1f); val b: Top = weight(1f) }
    /// Card { val q: Modifier = Modifier.weight(1f); val b: Top = weight(1f) }
    /// LazyColumn { items(listOf("a")) { val q: Modifier = Modifier.fillParentMaxWidth()
    ///     val b: Top = fillParentMaxWidth() } }
    /// ```
    /// and rejects each line with the other type: the scope's properties and NavGraphBuilder's
    /// `navigation` win; `Modifier.x()` is the scope's extension; a bare `x()` is the project's.
    #[test]
    fn compose_container_lambdas_keep_project_names_resolved_like_kotlinc() {
        let (i, t) = project(&[(
            "/p/C.kt",
            "package a\nobject Dimens {\n    val x = 1\n}\nclass Item {\n    companion object {\n        const val CONST = 1\n    }\n}\nfun Header() {}\nfun weight(f: Float) {}\nfun fillParentMaxWidth() {}\nval limit = 1\nval maxWidth = 1\nfun Screen(xs: List<String>, nav: Nav) {\n    Card { Header(); weight(1f); limit; Dimens.x; Item.CONST }\n    Dialog({}) { Header(); weight(1f); limit; Dimens.x; Item.CONST }\n    LazyColumn { items(xs) { Header(); fillParentMaxWidth(); limit; Dimens.x; Item.CONST } }\n    Button(onClick = {}) { Header() }\n    AnimatedVisibility(true) { Header() }\n    NavHost(nav, \"a\") { composable(\"a\") { Header() } }\n    BoxWithConstraints { maxWidth; Header() }\n    Modifier.weight(1f)\n    AnimatedVisibility(true) { transition; Modifier.animateEnterExit(); animateEnterExit() }\n    NavHost(nav, \"a\") { route; id; navigation(\"x\", \"y\") { }; composable(\"a\") { route } }\n    Button(onClick = {}) { Modifier.weight(1f); weight(1f) }\n}\nval transition = 1\nval route = 1\nval id = 1\nfun Modifier.weight(f: Float) {}\nfun animateEnterExit() {}\nfun Modifier.animateEnterExit() {}\nfun navigation(a: String, b: String, builder: NavGraphBuilder.() -> Unit) {}\n",
        )]);
        let r = Resolver::new(&i, &t);
        let c = |name, n| at(&r, "/p/C.kt", name, n);
        // Card: ColumnScope
        assert_eq!(c("Header", 2), "/p/C.kt:10", "Card: a project composable");
        assert_eq!(c("weight", 2), "/p/C.kt:11", "Card: a bare call is not ColumnScope's");
        assert_eq!(c("limit", 2), "/p/C.kt:13", "Card: a top-level val");
        assert_eq!(c("Dimens", 2), "/p/C.kt:2", "Card: an object");
        assert_eq!(c("x", 2), "/p/C.kt:3", "Card: an object's val");
        assert_eq!(c("Item", 2), "/p/C.kt:5", "Card: a class");
        assert_eq!(c("CONST", 2), "/p/C.kt:7", "Card: a companion constant");
        // Dialog: no receiver
        assert_eq!(c("Header", 3), "/p/C.kt:10", "Dialog");
        assert_eq!(c("weight", 3), "/p/C.kt:11", "Dialog: no receiver to hide it");
        assert_eq!(c("Item", 3), "/p/C.kt:5", "Dialog");
        // items: LazyItemScope
        assert_eq!(c("Header", 4), "/p/C.kt:10", "items");
        assert_eq!(c("fillParentMaxWidth", 2), "/p/C.kt:12", "items: a bare call");
        assert_eq!(c("limit", 4), "/p/C.kt:13", "items");
        assert_eq!(c("Dimens", 4), "/p/C.kt:2", "items");
        assert_eq!(c("Item", 4), "/p/C.kt:5", "items");
        // RowScope, AnimatedVisibilityScope, NavGraphBuilder + AnimatedContentScope
        assert_eq!(c("Header", 5), "/p/C.kt:10", "Button");
        assert_eq!(c("Header", 6), "/p/C.kt:10", "AnimatedVisibility");
        assert_eq!(c("Header", 7), "/p/C.kt:10", "NavHost and composable");
        // BoxWithConstraintsScope: its own property wins
        assert_eq!(c("maxWidth", 2), "-", "BoxWithConstraintsScope.maxWidth");
        assert_eq!(c("Header", 8), "/p/C.kt:10", "BoxWithConstraints");
        // extensions on Modifier: outside a scope the project's, in one the scope's
        assert_eq!(c("weight", 4), "/p/C.kt:31", "Modifier.weight outside");
        assert_eq!(c("weight", 5), "-", "Button: RowScope's Modifier.weight");
        assert_eq!(c("weight", 6), "/p/C.kt:11", "Button: a bare call");
        assert_eq!(c("animateEnterExit", 1), "-", "AnimatedVisibilityScope's");
        assert_eq!(c("animateEnterExit", 2), "/p/C.kt:32", "a bare call");
        // the scopes' properties and NavGraphBuilder's members win
        assert_eq!(c("transition", 1), "-", "AnimatedVisibilityScope.transition");
        assert_eq!(c("route", 1), "-", "NavGraphBuilder.route");
        assert_eq!(c("id", 1), "-", "NavGraphBuilder.id");
        assert_eq!(c("navigation", 1), "-", "NavGraphBuilder.navigation");
        assert_eq!(c("route", 2), "-", "composable: NavGraphBuilder.route");
    }

    /// kotlinc (see [`closes_type_args`]): `foo(a < b, Item.CONST)` in a library receiver's
    /// lambda is a comparison, and `Item` is the receiver's `val Item`; `mapOf<String, Item>()`
    /// has type arguments.
    #[test]
    fn a_comparison_in_call_arguments_is_no_type_position_like_kotlinc() {
        let (i, t) = project(&[(
            "/p/L.kt",
            "package a\nclass Item {\n    companion object {\n        const val CONST = 1\n    }\n}\nfun foo(c: Boolean, n: Int) {}\nfun go(a: Int, b: Int) {\n    head { foo(a < b, Item.CONST) }\n    head { foo(a<b, Item.CONST) }\n    head { mapOf<String, Item>() }\n}\n",
        )]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/L.kt", "Item", 2), "-", "`a < b, Item`");
        assert_eq!(at(&r, "/p/L.kt", "Item", 3), "-", "`a<b, Item`");
        assert_eq!(at(&r, "/p/L.kt", "Item", 4), "/p/L.kt:2", "type arguments");
    }

    /// kotlinc 2.1.20 on
    /// ```text
    /// @Target(AnnotationTarget.TYPE) annotation class Composable
    /// class Lib { val Item = "Lib.Item.val"; val String = "Lib.String.val"
    ///     val Unit = "Lib.Unit.val" }
    /// class Item
    /// inline fun <reified T> tn(): String = typeOf<T>().toString()
    /// fun head(b: Lib.() -> String) = Lib().b()
    /// println(head { tn<Map<String, (Int) -> Item>>() })
    /// println(head { tn<Map<Item, @Composable () -> Unit>>() })
    /// println(head {
    ///     mapOf<Item, suspend (Int) -> Unit>(Item() to {}).keys.first().javaClass.name })
    /// println(head { tn<Map<(Int) -> Unit, Item>>() })
    /// println(head { Item }); println(head { listOf(1).map { n -> Item }.first() })
    /// ```
    /// prints `Map<kotlin.String, (kotlin.Int) -> Item>`, `Map<Item, () -> kotlin.Unit>`, `Item`,
    /// `Map<(kotlin.Int) -> kotlin.Unit, Item>`, then Lib.Item.val twice: in type arguments a
    /// function type is a type and every name in it is a class, not the receiver's `val`; after a
    /// lambda's `->` the name is the receiver's `val`. With `val n` in `Lib` too,
    /// `head { val f = { m: Map<Key, Item>, n: Int -> "$n " + m.values.first().javaClass.name }`
    /// `f(mapOf(Key() to Item()), 3) }` prints `3 Item`: both are the lambda's parameters.
    #[test]
    fn function_types_in_type_arguments_keep_a_type_position_like_kotlinc() {
        let (i, t) = project(&[(
            "/p/F.kt",
            "package a\nclass Item\nclass Key\nfun go() {\n    head { tn<Map<Key, (Int) -> Item>>() }\n    head { tn<Map<Key, @Composable () -> Item>>() }\n    head { tn<Map<Key, suspend (Item) -> Unit>>() }\n    head { tn<Map<(Int) -> Unit, Item>>() }\n    head { listOf(1).map { n -> Item } }\n    head { { m: Map<Key, Item>, n: Int -> n } }\n}\n",
        )]);
        let r = Resolver::new(&i, &t);
        let item = |n| at(&r, "/p/F.kt", "Item", n);
        let key = |n| at(&r, "/p/F.kt", "Key", n);
        assert_eq!(key(2), "/p/F.kt:3", "before a function type");
        assert_eq!(item(2), "/p/F.kt:2", "a function type's result");
        assert_eq!(key(3), "/p/F.kt:3", "before a @Composable function type");
        assert_eq!(item(3), "/p/F.kt:2", "a @Composable function type's result");
        assert_eq!(key(4), "/p/F.kt:3", "before a suspend function type");
        assert_eq!(item(4), "/p/F.kt:2", "a suspend function type's parameter");
        assert_eq!(item(5), "/p/F.kt:2", "after a function type");
        assert_eq!(item(6), "-", "after a lambda's arrow: the receiver's member");
        assert_eq!(item(7), "/p/F.kt:2", "in a lambda parameter's type");
        assert_eq!(at(&r, "/p/F.kt", "n", 3), "local", "the parameter after it");
    }

    /// kotlinc 2.1.20 compiles `typealias F = (Int) ->` / `String` and `typealias G = (Int)` /
    /// `-> String` (each on two lines) and prints f1g2 for `f(1) + g(2)`. On
    /// `when { a < (b) -> c > d` it reports "property access cannot have explicit type
    /// arguments": a `>` after a function type closes type arguments.
    #[test]
    fn a_function_type_alias_goes_on_past_an_arrow_and_ends_at_its_line() {
        let text = "package a\ntypealias F = (Int) -> String\nval x = 1\ntypealias G = (Int) ->\n    String\ntypealias H = (Int)\n    -> String\nval y = 2\n";
        let (i, t) = project(&[("/p/A.kt", text)]);
        let r = Resolver::new(&i, &t);
        let f = r.file(Path::new("/p/A.kt")).unwrap();
        let off = |name: &str| f.syms.decls.iter().find(|d| d.name == name).unwrap().offset;
        let alias = |name| f.alias_text(&(PathBuf::from("/p/A.kt"), off(name))).unwrap();
        assert_eq!(alias("F"), "(Int) -> String", "ends at its line");
        assert_eq!(alias("G"), "(Int) ->\n    String", "an arrow at the line end");
        assert_eq!(alias("H"), "(Int)\n    -> String", "an arrow at the line start");
        // the aliased type read as an expression (`typealias` in `type_text`)
        let ti = f.tok_at(off("G")).unwrap();
        let e = f.expr_end(ti + 2, f.toks.len());
        assert_eq!(&f.text[f.start(ti + 2)..f.end(e - 1)], "(Int) ->\n    String");
    }

    #[test]
    fn type_arguments_past_the_scan_bound_are_not_read_as_a_type_position() {
        let near = format!("{}Item", "A, ".repeat(10));
        let far = format!("Item{}", ", A".repeat(TYPE_ARGS_SCAN));
        let text = format!(
            "package a\nclass A\nclass Item\nfun go() {{\n    head {{ listOf<{near}>() }}\n    head {{ listOf<{far}>() }}\n}}\n"
        );
        let (i, t) = project(&[("/p/B.kt", text.as_str())]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/B.kt", "Item", 2), "/p/B.kt:3", "within the bound");
        assert_eq!(at(&r, "/p/B.kt", "Item", 3), "-", "its `>` past the bound");
    }

    #[test]
    fn a_name_late_in_a_long_argument_list_reads_a_bounded_window_back() {
        let args: Vec<String> = (0..500).map(|k| format!("a{k}")).collect();
        let text = format!(
            "package a\nfun go() {{\n    head {{ foo({}) }}\n}}\n",
            args.join(", ")
        );
        let (i, t) = project(&[("/p/A.kt", text.as_str())]);
        let r = Resolver::new(&i, &t);
        TYPE_SCAN_STEPS.set(0);
        assert_eq!(at(&r, "/p/A.kt", "a499", 1), "-");
        let steps = TYPE_SCAN_STEPS.get();
        assert!(
            (1..=TYPE_ARGS_SCAN).contains(&steps),
            "{steps} tokens read back"
        );
    }

    // ---------------------------------------------------------------- Java accessors (bug 1)

    const PREFS: &str = "package a;
public interface Prefs {
    String getPendingAttempt();
    void setPendingAttempt(String v);
    boolean isEnabled();
    void setEnabled(boolean on);
    String getURL();
    String getURLString();
    static Prefs create() { return null; }
    void setOnlyWrite(int v);
    int getCount();
    void setCount(int c);
    void setCount(String c);
    static String getShared() { return \"\"; }
    private String getHidden() { return \"\"; }
}
";

    const SYNC: &str = "package a
class Sync(private val prefs: Prefs, private val other: Other, private val k: K) {
    fun run() {
        prefs.pendingAttempt = \"x\"
        val a = prefs.pendingAttempt
        prefs?.pendingAttempt = null
        if (prefs.pendingAttempt == \"y\") {}
        other.pendingAttempt = \"z\"
        with(prefs) { pendingAttempt = null }
        prefs.apply { pendingAttempt = \"q\" }
        prefs.count += 1
        prefs.count++
        val g = prefs.getPendingAttempt()
        prefs.setPendingAttempt(\"e\")
        val u = prefs.url + prefs.urlString
        val e = prefs.isEnabled
        prefs.isEnabled = false
        val r = Prefs::pendingAttempt
        val s = prefs.shared
        prefs.onlyWrite = 3
        val h = prefs.hidden
        ++prefs.count
        val t = k.thing
    }
}
abstract class Sub : Prefs {
    fun f() { pendingAttempt = \"s\"; val b = pendingAttempt }
}
";

    const OTHER: &str = "package a\nclass Other { var pendingAttempt: String? = null }\nclass K { fun getThing(): Int = 1 }\n";

    fn accessor_project() -> (Index, Texts) {
        project(&[
            ("/p/Prefs.java", PREFS),
            ("/p/Sync.kt", SYNC),
            ("/p/Other.kt", OTHER),
        ])
    }

    /// Uses of the declaration `name` on `line` of `path` in `files`, as `file:line` and its
    /// read / write tag (`R`, `W`, `B`, `-`).
    fn tagged(r: &Resolver, path: &str, name: &str, line: usize, files: &[&str]) -> Vec<String> {
        let f = r.file(Path::new(path)).unwrap();
        let d = f
            .syms
            .decls
            .iter()
            .find(|d| d.name == name && f.text[..d.offset].matches('\n').count() + 1 == line)
            .unwrap_or_else(|| panic!("no {name} on line {line} of {path}"));
        let target = (PathBuf::from(path), d.offset);
        let mut out = Vec::new();
        for p in files {
            let text = r.texts.read(Path::new(p)).unwrap();
            for (_, o, a) in r.usages_with_access(
                std::slice::from_ref(&target),
                &r.names_of(std::slice::from_ref(&target)),
                Path::new(p),
                &text,
                false,
            ) {
                let tag = match a {
                    Some(Access::Read) => "R",
                    Some(Access::Write) => "W",
                    Some(Access::Both) => "B",
                    Some(Access::Doc) => "D",
                    None => "-",
                };
                out.push((p.to_string(), text[..o].matches('\n').count() + 1, tag));
            }
        }
        out.sort();
        out.into_iter()
            .map(|(p, l, tag)| format!("{p}:{l} {tag}"))
            .collect()
    }

    #[test]
    fn kotlin_property_syntax_writes_mean_the_java_setter_and_reads_the_getter() {
        // edge cases 3, 4, 5, 6: receiver-typed, implicit receivers, read / write, explicit calls
        let (i, t) = accessor_project();
        let r = Resolver::new(&i, &t);
        let files = ["/p/Sync.kt", "/p/Other.kt"];
        assert_eq!(
            tagged(&r, "/p/Prefs.java", "setPendingAttempt", 4, &files),
            [
                "/p/Sync.kt:4 W",
                "/p/Sync.kt:6 W",
                "/p/Sync.kt:9 W",
                "/p/Sync.kt:10 W",
                "/p/Sync.kt:14 W",
                "/p/Sync.kt:18 B",
                "/p/Sync.kt:27 W",
            ]
        );
        assert_eq!(
            tagged(&r, "/p/Prefs.java", "getPendingAttempt", 3, &files),
            [
                "/p/Sync.kt:5 R",
                "/p/Sync.kt:7 R",
                "/p/Sync.kt:13 R",
                "/p/Sync.kt:18 B",
                "/p/Sync.kt:27 R",
            ]
        );
    }

    #[test]
    fn another_type_with_the_same_property_name_is_no_use_of_the_java_accessor() {
        // edge case 3
        let (i, t) = accessor_project();
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/Sync.kt", "pendingAttempt", 5), "/p/Other.kt:2");
        assert_eq!(
            tagged(&r, "/p/Other.kt", "pendingAttempt", 2, &["/p/Sync.kt"]),
            ["/p/Sync.kt:8 W"]
        );
    }

    #[test]
    fn compound_assignments_and_increments_are_both_read_and_write() {
        // edge case 5: `+=`, `++` after and before
        let (i, t) = accessor_project();
        let r = Resolver::new(&i, &t);
        let both = ["/p/Sync.kt:11 B", "/p/Sync.kt:12 B", "/p/Sync.kt:22 B"];
        assert_eq!(
            tagged(&r, "/p/Prefs.java", "getCount", 11, &["/p/Sync.kt"]),
            both
        );
        assert_eq!(
            tagged(&r, "/p/Prefs.java", "setCount", 12, &["/p/Sync.kt"]),
            both
        );
        assert!(
            tagged(&r, "/p/Prefs.java", "setCount", 13, &["/p/Sync.kt"]).is_empty(),
            "a setter of another type than the getter is no property setter"
        );
    }

    #[test]
    fn go_to_declaration_on_kotlin_property_syntax_opens_the_getter_or_the_setter() {
        let (i, t) = accessor_project();
        let r = Resolver::new(&i, &t);
        assert_eq!(
            at(&r, "/p/Sync.kt", "pendingAttempt", 1),
            "/p/Prefs.java:4",
            "a write"
        );
        assert_eq!(
            at(&r, "/p/Sync.kt", "pendingAttempt", 2),
            "/p/Prefs.java:3",
            "a read"
        );
        assert_eq!(
            at(&r, "/p/Sync.kt", "pendingAttempt", 4),
            "/p/Prefs.java:3",
            "a comparison reads"
        );
        assert_eq!(
            at(&r, "/p/Sync.kt", "count", 1),
            "/p/Prefs.java:11 /p/Prefs.java:12",
            "`+=` calls both"
        );
    }

    #[test]
    fn java_getters_get_kotlins_property_names_for_capitals_and_is() {
        // edge case 1: getURL is `url`, getURLString `urlString`, isEnabled / setEnabled `isEnabled`
        let (i, t) = accessor_project();
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/Sync.kt", "url", 1), "/p/Prefs.java:7");
        assert_eq!(at(&r, "/p/Sync.kt", "urlString", 1), "/p/Prefs.java:8");
        assert_eq!(at(&r, "/p/Sync.kt", "isEnabled", 1), "/p/Prefs.java:5");
        assert_eq!(
            at(&r, "/p/Sync.kt", "isEnabled", 2),
            "/p/Prefs.java:6",
            "a write: setEnabled"
        );
        assert_eq!(
            tagged(&r, "/p/Prefs.java", "setEnabled", 6, &["/p/Sync.kt"]),
            ["/p/Sync.kt:17 W"]
        );
    }

    #[test]
    fn static_private_setter_only_and_kotlin_get_functions_are_no_property() {
        // edge case 2
        let (i, t) = accessor_project();
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/Sync.kt", "shared", 1), "-", "a static getter");
        assert_eq!(at(&r, "/p/Sync.kt", "hidden", 1), "-", "a private getter");
        assert_eq!(
            at(&r, "/p/Sync.kt", "onlyWrite", 1),
            "-",
            "a setter with no getter"
        );
        assert_eq!(
            at(&r, "/p/Sync.kt", "thing", 1),
            "-",
            "a Kotlin fun getThing()"
        );
        assert!(tagged(&r, "/p/Prefs.java", "getShared", 14, &["/p/Sync.kt"]).is_empty());
        assert!(tagged(&r, "/p/Prefs.java", "setOnlyWrite", 10, &["/p/Sync.kt"]).is_empty());
    }

    #[test]
    fn property_syntax_on_a_receiver_of_unknown_type_means_the_accessor_of_the_class_the_file_names()
     {
        // a mocking lambda (`every { }`) hides the receiver's type, like for a plain member
        let (i, t) = project(&[
            ("/p/Prefs.java", PREFS),
            (
                "/p/T.kt",
                "package a\nclass T {\n    val prefs: Prefs = mockk()\n    fun f() {\n        every { prefs.pendingAttempt } answers { 1 }\n        every { prefs.pendingAttempt = any() } answers { 2 }\n    }\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(
            tagged(&r, "/p/Prefs.java", "setPendingAttempt", 4, &["/p/T.kt"]),
            ["/p/T.kt:6 W"]
        );
        assert_eq!(
            tagged(&r, "/p/Prefs.java", "getPendingAttempt", 3, &["/p/T.kt"]),
            ["/p/T.kt:5 R"]
        );
    }

    #[test]
    fn a_java_setter_called_with_a_lambda_type_arguments_or_referenced_keeps_its_meaning() {
        // review M1: only the property spelling is filtered by read / write, like the parent
        let (i, t) = project(&[
            (
                "/p/V.java",
                "package a;\npublic class V {\n    public void setOnClick(Runnable r) {}\n    public <T> void setThing(T t) {}\n    public void setName(String n) {}\n    public String getName() { return null; }\n    public boolean isOn() { return true; }\n    public void setOn(boolean on) {}\n}\n",
            ),
            (
                "/p/U.kt",
                "package a\nfun f(v: V) {\n    v.setOnClick { }\n    v.setThing<String>(\"x\")\n    val m = v::setName\n    val g = v::getName\n    val s = V::setName\n    if (v.isOn) {}\n    v.isOn { }\n    val k = V::isOn\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(
            at(&r, "/p/U.kt", "setOnClick", 1),
            "/p/V.java:3",
            "a trailing lambda"
        );
        assert_eq!(
            at(&r, "/p/U.kt", "setThing", 1),
            "/p/V.java:4",
            "type arguments"
        );
        assert_eq!(
            at(&r, "/p/U.kt", "setName", 1),
            "/p/V.java:5",
            "a bound reference"
        );
        assert_eq!(at(&r, "/p/U.kt", "getName", 1), "/p/V.java:6");
        assert_eq!(
            at(&r, "/p/U.kt", "setName", 2),
            "/p/V.java:5",
            "an unbound reference"
        );
        assert_eq!(
            at(&r, "/p/U.kt", "isOn", 1),
            "/p/V.java:7",
            "the property spelling reads"
        );
        assert_eq!(
            at(&r, "/p/U.kt", "isOn", 2),
            "/p/V.java:7",
            "a call with a lambda"
        );
        // the tags: an explicit reference has the accessor's role, not both
        assert_eq!(
            tagged(&r, "/p/V.java", "setName", 5, &["/p/U.kt"]),
            ["/p/U.kt:5 W", "/p/U.kt:7 W"]
        );
        assert_eq!(
            tagged(&r, "/p/V.java", "getName", 6, &["/p/U.kt"]),
            ["/p/U.kt:6 R"]
        );
        assert_eq!(
            tagged(&r, "/p/V.java", "isOn", 7, &["/p/U.kt"]),
            ["/p/U.kt:8 R", "/p/U.kt:9 R", "/p/U.kt:10 R"],
            "a reference to the getter itself reads"
        );
    }

    #[test]
    fn a_java_field_beats_a_getter_of_the_same_property_name() {
        // review minor 3: Kotlin reads `x.foo` as the public field when there is one
        let (i, t) = project(&[
            (
                "/p/F.java",
                "package a;\npublic class F {\n    public int foo;\n    public int getFoo() { return foo; }\n}\n",
            ),
            ("/p/U.kt", "package a\nfun f(x: F) = x.foo\n"),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/U.kt", "foo", 1), "/p/F.java:3");
    }

    #[test]
    fn a_prefix_increment_on_a_call_chain_is_both_and_a_named_argument_is_no_write() {
        // review minor 3
        let (i, t) = project(&[
            ("/p/Prefs.java", PREFS),
            (
                "/p/U.kt",
                "package a\nclass Box(var size: Int)\nclass H(val p: Prefs) { fun p() = p }\nfun f(h: H) {\n    ++h.p().count\n    val b = Box(size = 1)\n    b.size = 2\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(
            tagged(&r, "/p/Prefs.java", "getCount", 11, &["/p/U.kt"]),
            ["/p/U.kt:5 B"]
        );
        assert_eq!(
            tagged(&r, "/p/U.kt", "size", 2, &["/p/U.kt"]),
            ["/p/U.kt:6 -", "/p/U.kt:7 W"],
            "a named argument passes a value: neither read nor write of the property"
        );
    }

    #[test]
    fn property_syntax_on_an_unknown_receiver_needs_the_class_named_in_the_file() {
        // review minor 4
        let (i, t) = project(&[
            ("/p/Prefs.java", PREFS),
            (
                "/p/T.kt",
                "package a\nclass T {\n    val p = make()\n    fun f() {\n        every { p.pendingAttempt = any() } answers { 2 }\n    }\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert!(tagged(&r, "/p/Prefs.java", "setPendingAttempt", 4, &["/p/T.kt"]).is_empty());
    }

    #[test]
    fn on_an_unknown_receiver_a_class_named_only_in_a_comment_is_enough_like_for_members() {
        // review r2 m5: the accepted limit, the same rule as a plain member's
        let (i, t) = project(&[
            ("/p/Prefs.java", PREFS),
            (
                "/p/T.kt",
                "package a\n// not a Prefs at all\nclass T {\n    val p = make()\n    fun f() {\n        every { p.pendingAttempt = any() } answers { 2 }\n        p.isEnabled()\n    }\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/T.kt", "pendingAttempt", 1), "/p/Prefs.java:4");
        assert_eq!(at(&r, "/p/T.kt", "isEnabled", 1), "/p/Prefs.java:5");
    }

    #[test]
    fn a_java_file_does_not_read_a_java_getter_as_a_property() {
        let (i, t) = project(&[
            ("/p/Prefs.java", PREFS),
            (
                "/p/J.java",
                "package a;\nclass J {\n    void f(Prefs p) {\n        Object o = p.pendingAttempt;\n        Object q = p.getPendingAttempt();\n    }\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/J.java", "pendingAttempt", 1), "-");
        assert_eq!(
            at(&r, "/p/J.java", "getPendingAttempt", 1),
            "/p/Prefs.java:3"
        );
    }

    #[test]
    fn a_use_through_a_kotlin_override_of_the_java_getter_counts() {
        // edge case 7
        let (i, t) = project(&[
            ("/p/Prefs.java", PREFS),
            (
                "/p/Over.kt",
                "package a\nabstract class Over : Prefs {\n    override fun getPendingAttempt(): String = \"\"\n}\nclass U(val o: Over) {\n    val x = o.pendingAttempt\n    val y = o.getPendingAttempt()\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(
            tagged(&r, "/p/Prefs.java", "getPendingAttempt", 3, &["/p/Over.kt"]),
            ["/p/Over.kt:6 R", "/p/Over.kt:7 R"]
        );
    }

    const BOX: &str = "package a
class Box(var size: Int, private var hidden: Int, @JvmField var direct: Int) {
    @get:JvmName(\"total\") val sum: Int = 0
    @JvmField var raw: Int = 0
    private var secret: Int = 0
    val isOn: Boolean = true
    var name: String = \"\"
}
";

    const USE: &str = "package a;
class Use {
    void f(Box b) {
        int a = b.getSize();
        b.setSize(3);
        int t = b.total();
        int g = b.getSum();
        int w = b.raw;
        b.getRaw();
        b.getSecret();
        boolean o = b.isOn();
        b.setName(\"n\");
        b.getHidden();
        int d = b.direct;
        b.getDirect();
    }
}
";

    #[test]
    fn java_calls_of_a_kotlin_propertys_accessors_are_its_uses() {
        // edge case 8: get / set / is, @get:JvmName, @JvmField, private
        let (i, t) = project(&[("/p/Box.kt", BOX), ("/p/Use.java", USE)]);
        let r = Resolver::new(&i, &t);
        let f = ["/p/Use.java"];
        assert_eq!(
            tagged(&r, "/p/Box.kt", "size", 2, &f),
            ["/p/Use.java:4 R", "/p/Use.java:5 W"]
        );
        assert_eq!(
            tagged(&r, "/p/Box.kt", "sum", 3, &f),
            ["/p/Use.java:6 R"],
            "its @get:JvmName only"
        );
        assert_eq!(
            tagged(&r, "/p/Box.kt", "raw", 4, &f),
            ["/p/Use.java:8 R"],
            "@JvmField: the field"
        );
        assert!(
            tagged(&r, "/p/Box.kt", "secret", 5, &f).is_empty(),
            "private: no accessors"
        );
        assert_eq!(tagged(&r, "/p/Box.kt", "isOn", 6, &f), ["/p/Use.java:11 R"]);
        assert_eq!(tagged(&r, "/p/Box.kt", "name", 7, &f), ["/p/Use.java:12 W"]);
        // constructor properties: their modifiers and annotations are read before `var`
        assert!(
            tagged(&r, "/p/Box.kt", "hidden", 2, &f).is_empty(),
            "private"
        );
        assert_eq!(
            tagged(&r, "/p/Box.kt", "direct", 2, &f),
            ["/p/Use.java:14 R"],
            "@JvmField"
        );
        assert_eq!(
            at(&r, "/p/Use.java", "getSize", 1),
            "/p/Box.kt:2",
            "go to declaration too"
        );
    }

    #[test]
    fn a_kotlin_call_of_a_kotlin_propertys_java_getter_is_no_use() {
        let (i, t) = project(&[
            ("/p/Box.kt", BOX),
            ("/p/K.kt", "package a\nfun f(b: Box) = b.getSize()\n"),
        ]);
        let r = Resolver::new(&i, &t);
        assert!(tagged(&r, "/p/Box.kt", "size", 2, &["/p/K.kt"]).is_empty());
    }

    #[test]
    fn the_search_names_of_an_accessor_are_its_property_names() {
        // edge case 10: the file filter must look for the other spelling
        let (i, t) = project(&[("/p/Prefs.java", PREFS), ("/p/Box.kt", BOX)]);
        let r = Resolver::new(&i, &t);
        let decl = |p: &str, name: &str| {
            let f = r.file(Path::new(p)).unwrap();
            (
                PathBuf::from(p),
                f.syms.decls.iter().find(|d| d.name == name).unwrap().offset,
            )
        };
        assert_eq!(
            r.names_of(&[decl("/p/Prefs.java", "setPendingAttempt")]),
            [vec![
                "setPendingAttempt".to_string(),
                "pendingAttempt".into()
            ]]
        );
        assert_eq!(
            r.names_of(&[decl("/p/Prefs.java", "getShared")]),
            [vec!["getShared".to_string()]]
        );
        assert_eq!(
            r.names_of(&[decl("/p/Box.kt", "size")]),
            [vec!["size".to_string(), "getSize".into(), "setSize".into()]]
        );
        assert_eq!(
            r.names_of(&[decl("/p/Box.kt", "secret")]),
            [vec!["secret".to_string()]]
        );
    }

    // ---------------------------------------------------------------- review r5

    #[test]
    fn a_static_setter_imported_under_another_name_keeps_its_declaration() {
        // r5 #1: `update(true)` is the method `setFlag`, as before the accessors: no property use
        let (i, t) = project(&[
            (
                "/p/Flags.java",
                "package a;\npublic class Flags {\n    public static void setFlag(boolean flag) {}\n    public static boolean getFlag() { return true; }\n}\n",
            ),
            (
                "/p/U.kt",
                "package b\nimport a.Flags.setFlag as update\nimport a.Flags.getFlag as read\nfun f() {\n    update(true)\n    val x = read()\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/U.kt", "update", 2), "/p/Flags.java:3");
        assert_eq!(at(&r, "/p/U.kt", "read", 2), "/p/Flags.java:4");
    }

    #[test]
    fn a_getter_and_a_setter_in_two_classes_of_one_hierarchy_make_one_property() {
        // r5 #2: `Child.setName` over `Base.getName`: the read finds the getter above
        let (i, t) = project(&[
            (
                "/p/Base.java",
                "package a;\npublic class Base {\n    public String getName() { return null; }\n}\n",
            ),
            (
                "/p/Child.java",
                "package a;\npublic class Child extends Base {\n    public void setName(String n) {}\n}\n",
            ),
            (
                "/p/U.kt",
                "package b\nimport a.Child\nfun f(c: Child) {\n    val n = c.name\n    c.name = \"x\"\n    c.name += \"y\"\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/U.kt", "name", 1), "/p/Base.java:3", "the read");
        assert_eq!(at(&r, "/p/U.kt", "name", 2), "/p/Child.java:3", "the write");
        assert_eq!(
            at(&r, "/p/U.kt", "name", 3),
            "/p/Base.java:3 /p/Child.java:3",
            "the `+=`"
        );
    }

    #[test]
    fn a_getter_in_the_child_still_reads_when_its_setter_is_inherited() {
        // r5 #2, the other placement: the read is the child's getter; no wrong hit for the write
        let (i, t) = project(&[
            (
                "/p/Base.java",
                "package a;\npublic class Base {\n    public void setName(String n) {}\n}\n",
            ),
            (
                "/p/Child.java",
                "package a;\npublic class Child extends Base {\n    public String getName() { return null; }\n}\n",
            ),
            (
                "/p/U.kt",
                "package b\nimport a.Child\nfun f(c: Child) {\n    val n = c.name\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/U.kt", "name", 1), "/p/Child.java:3");
    }

    #[test]
    fn a_setter_of_another_generic_or_qualified_type_is_no_property_setter() {
        // r5 #3
        let (i, t) = project(&[
            (
                "/p/Items.java",
                "package c;\nimport java.util.List;\npublic class Items {\n    public List<String> getItems() { return null; }\n    public void setItems(List<Integer> x) {}\n    public List<String> getOk() { return null; }\n    public void setOk(List<String> x) {}\n}\n",
            ),
            ("/p/a/Value.java", "package a;\npublic class Value {}\n"),
            ("/p/b/Value.java", "package b;\npublic class Value {}\n"),
            (
                "/p/Holder.java",
                "package c;\npublic class Holder {\n    public a.Value getV() { return null; }\n    public void setV(b.Value v) {}\n    public a.Value getW() { return null; }\n    public void setW(a.Value v) {}\n}\n",
            ),
            (
                "/p/U.kt",
                "package d\nimport c.Items\nimport c.Holder\nfun f(i: Items, h: Holder) {\n    i.items = null\n    i.ok = null\n    h.v = null\n    h.w = null\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/U.kt", "items", 1), "-", "List<String> / List<Integer>");
        assert_eq!(at(&r, "/p/U.kt", "ok", 1), "/p/Items.java:7");
        assert_eq!(at(&r, "/p/U.kt", "v", 1), "-", "a.Value / b.Value");
        assert_eq!(at(&r, "/p/U.kt", "w", 1), "/p/Holder.java:6");
    }

    #[test]
    fn a_java_call_of_a_kotlin_property_getter_has_the_type_of_the_property() {
        // r5 #4: `box.getChild().ping()` navigates to `Child.ping`
        let (i, t) = project(&[
            (
                "/p/Box.kt",
                "package a\nclass Child {\n    fun ping() {}\n}\nclass Box(val child: Child)\n",
            ),
            (
                "/p/W.java",
                "package b;\nimport a.Box;\nclass W {\n    void f(Box box) {\n        box.getChild().ping();\n    }\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/W.java", "getChild", 1), "/p/Box.kt:5");
        assert_eq!(at(&r, "/p/W.java", "ping", 1), "/p/Box.kt:3");
    }

    #[test]
    fn java_sees_no_private_setter_and_labels_a_renamed_setter_a_write() {
        // r5 #5
        let (i, t) = project(&[
            (
                "/p/Box.kt",
                "package a\nclass Box {\n    var count = 0\n        private set\n    @set:JvmName(\"assign\")\n    var level = 0\n}\n",
            ),
            (
                "/p/W.java",
                "package b;\nimport a.Box;\nclass W {\n    void f(Box box) {\n        box.setCount(1);\n        box.assign(1);\n        box.getCount();\n    }\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/W.java", "setCount", 1), "-", "private set");
        assert_eq!(at(&r, "/p/W.java", "getCount", 1), "/p/Box.kt:3");
        assert_eq!(at(&r, "/p/W.java", "assign", 1), "/p/Box.kt:6");
        assert_eq!(
            tagged(&r, "/p/Box.kt", "level", 6, &["/p/W.java"]),
            ["/p/W.java:6 W"]
        );
    }

    #[test]
    fn plus_assign_on_a_property_reads_it_and_never_calls_the_setter() {
        // r5 #6: `p.bag += 1` calls `Bag.plusAssign`; `p.n += 1` reads and writes `n`
        let (i, t) = project(&[
            (
                "/p/Bag.kt",
                "package a\nclass Bag {\n    operator fun plusAssign(i: Int) {}\n}\n",
            ),
            (
                "/p/Prefs.java",
                "package a;\npublic class Prefs {\n    public Bag getBag() { return null; }\n    public void setBag(Bag b) {}\n    public int getN() { return 0; }\n    public void setN(int n) {}\n}\n",
            ),
            (
                "/p/U.kt",
                "package b\nimport a.Prefs\nfun f(p: Prefs) {\n    p.bag += 1\n    p.n += 1\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/U.kt", "bag", 1), "/p/Prefs.java:3");
        assert!(tagged(&r, "/p/Prefs.java", "setBag", 4, &["/p/U.kt"]).is_empty());
        assert_eq!(
            tagged(&r, "/p/Prefs.java", "getBag", 3, &["/p/U.kt"]),
            ["/p/U.kt:4 R"]
        );
        assert_eq!(at(&r, "/p/U.kt", "n", 1), "/p/Prefs.java:5 /p/Prefs.java:6");
        assert_eq!(
            tagged(&r, "/p/Prefs.java", "setN", 6, &["/p/U.kt"]),
            ["/p/U.kt:5 B"]
        );
    }

    #[test]
    fn an_unknown_receiver_finds_an_acronym_getter_and_never_merges_two_classes() {
        // r5 #9
        let (i, t) = project(&[
            (
                "/p/a/Prefs.java",
                "package a;\npublic class Prefs {\n    public String getURL() { return null; }\n    public int getFoo() { return 0; }\n}\n",
            ),
            (
                "/p/b/Prefs.java",
                "package b;\npublic class Prefs {\n    public int getFoo() { return 0; }\n}\n",
            ),
            (
                "/p/T.kt",
                "package c\n// Prefs\nclass T {\n    val p = make()\n    fun f() {\n        every { p.url } answers { 1 }\n        every { p.foo } answers { 1 }\n    }\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/T.kt", "url", 1), "/p/a/Prefs.java:3");
        assert_eq!(at(&r, "/p/T.kt", "foo", 1), "-", "a.Prefs and b.Prefs are two");
    }

    // ---------------------------------------------------------------- review r7

    #[test]
    fn a_static_setter_aliased_to_its_property_name_keeps_its_declaration() {
        // r7 #1: `flag(true)` is the method `setFlag`, though `flag` is also its property spelling
        let (i, t) = project(&[
            (
                "/p/Flags.java",
                "package a;\npublic class Flags {\n    public static void setFlag(boolean flag) {}\n    public static boolean getFlag() { return true; }\n}\n",
            ),
            (
                "/p/U.kt",
                "package b\nimport a.Flags.setFlag as flag\nimport a.Flags.getFlag as update\nfun f() {\n    flag(true)\n    val x = update()\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/U.kt", "flag", 2), "/p/Flags.java:3");
        assert_eq!(at(&r, "/p/U.kt", "update", 2), "/p/Flags.java:4", "the control");
    }

    #[test]
    fn a_property_spelled_with_a_soft_keyword_is_found_from_its_accessors() {
        // r7 #2: `b.value` and `d.open` are names, not keywords, after a dot
        let (i, t) = project(&[
            (
                "/p/Box.java",
                "package a;\npublic class Box {\n    public int getValue() { return 0; }\n    public void setValue(int v) {}\n    public boolean getOpen() { return true; }\n    public void setOpen(boolean o) {}\n}\n",
            ),
            (
                "/p/U.kt",
                "package a\nfun f(b: Box) {\n    val n = b.value\n    b.value = 1\n    val o = b.open\n    b.open = false\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        let u = ["/p/U.kt"];
        assert_eq!(tagged(&r, "/p/Box.java", "getValue", 3, &u), ["/p/U.kt:3 R"]);
        assert_eq!(tagged(&r, "/p/Box.java", "setValue", 4, &u), ["/p/U.kt:4 W"]);
        assert_eq!(tagged(&r, "/p/Box.java", "getOpen", 5, &u), ["/p/U.kt:5 R"]);
        assert_eq!(tagged(&r, "/p/Box.java", "setOpen", 6, &u), ["/p/U.kt:6 W"]);
    }

    #[test]
    fn plus_assign_is_chosen_like_kotlin_does() {
        // r7 #3: only an `operator` plusAssign counts, and `plus` beside it is the other way
        let (i, t) = project(&[
            (
                "/p/Bag.kt",
                "package a\nclass Bag {\n    fun plusAssign(n: Int) {}\n    operator fun plus(n: Int): Bag = this\n}\nclass Bag2\noperator fun Bag2.plusAssign(n: Int) {}\nclass Bag4 {\n    operator fun plusAssign(n: Int) {}\n    fun plus(n: Int): Bag4 = this\n}\n",
            ),
            (
                "/p/Prefs.java",
                "package a;\npublic class Prefs {\n    public Bag getBag() { return null; }\n    public void setBag(Bag b) {}\n    public Bag2 getBag2() { return null; }\n    public void setBag2(Bag2 b) {}\n    public Bag4 getBag4() { return null; }\n    public void setBag4(Bag4 b) {}\n}\n",
            ),
            (
                "/p/U.kt",
                "package a\nfun f(p: Prefs) {\n    p.bag += 1\n    p.bag2 += 1\n    p.bag4 += 1\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(
            at(&r, "/p/U.kt", "bag", 1),
            "/p/Prefs.java:3 /p/Prefs.java:4",
            "a plain fun plusAssign is no operator: `plus` and the setter"
        );
        assert_eq!(
            at(&r, "/p/U.kt", "bag2", 1),
            "/p/Prefs.java:5",
            "an operator extension plusAssign: the getter only"
        );
        assert_eq!(
            at(&r, "/p/U.kt", "bag4", 1),
            "/p/Prefs.java:7",
            "an operator plusAssign beside a plus that is no operator: the getter only"
        );
    }

    // ---------------------------------------------------------------- review r8

    #[test]
    fn a_kotlin_import_alias_spelled_like_a_jvm_getter_keeps_its_property() {
        // r8 #1: `import a.Settings.size as getSize`
        let (i, t) = project(&[
            ("/p/Settings.kt", "package a\nobject Settings {\n    val size = 1\n}\n"),
            (
                "/p/U.kt",
                "package b\nimport a.Settings.size as getSize\nfun f() {\n    val n = getSize\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        // (an object member imported by name is listed twice, as it always was)
        let got = at(&r, "/p/U.kt", "getSize", 2);
        assert!(got.split(' ').all(|d| d == "/p/Settings.kt:3"), "{got}");
    }

    #[test]
    fn plus_assign_is_taken_only_when_it_takes_the_operand() {
        // r8 #2: `plusAssign(String)` is no use for `+= 1`: `plus(Int)` and the setter are
        let (i, t) = project(&[
            (
                "/p/Bag.kt",
                "package a\nclass Bag {\n    operator fun plusAssign(s: String) {}\n    operator fun plus(n: Int): Bag = this\n}\n",
            ),
            (
                "/p/Prefs.java",
                "package a;\npublic class Prefs {\n    public Bag getBag() { return null; }\n    public void setBag(Bag b) {}\n}\n",
            ),
            (
                "/p/U.kt",
                "package a\nfun f(p: Prefs) {\n    p.bag += 1\n    p.bag += \"x\"\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        let f = r.file(Path::new("/p/U.kt")).unwrap();
        let on_line = |line: usize| {
            let o = crate::refactor::occurrences(&f.text, "bag")[line].start;
            match r.resolve(&f, o) {
                Res::Decls(v) => v.len(),
                _ => 0,
            }
        };
        assert_eq!(on_line(0), 2, "an Int operand: plus and the setter, both accessors");
        assert_eq!(on_line(1), 1, "a String operand: plusAssign, the getter only");
    }

    #[test]
    fn a_protected_kotlin_setter_is_for_a_java_subclass_receiver_or_package_only() {
        // r8 #3, r9 #2: outside the package Java allows `this` or a value of the subclass's type
        let (i, t) = project(&[
            (
                "/p/Box.kt",
                "package a\nopen class Box {\n    var size = 0\n        protected set\n}\n",
            ),
            (
                "/p/Sub.java",
                "package b;\nimport a.Box;\nclass Sub extends Box {\n    void f(Sub sub, Box other) {\n        this.setSize(1);\n        sub.setSize(1);\n        other.setSize(1);\n    }\n}\n",
            ),
            (
                "/p/W.java",
                "package c;\nimport a.Box;\nclass W {\n    void f(Box box) {\n        box.setSize(1);\n        box.getSize();\n    }\n}\n",
            ),
            (
                "/p/Same.java",
                "package a;\nclass Same {\n    void f(Box box) {\n        box.setSize(1);\n    }\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/Sub.java", "setSize", 1), "/p/Box.kt:3", "this");
        assert_eq!(at(&r, "/p/Sub.java", "setSize", 2), "/p/Box.kt:3", "a Sub");
        assert_eq!(at(&r, "/p/Sub.java", "setSize", 3), "-", "a Box, from the subclass");
        assert_eq!(at(&r, "/p/W.java", "setSize", 1), "-", "another class, another package");
        assert_eq!(at(&r, "/p/W.java", "getSize", 1), "/p/Box.kt:3", "the getter is public");
        assert_eq!(at(&r, "/p/Same.java", "setSize", 1), "/p/Box.kt:3", "the same package");
    }

    #[test]
    fn a_private_java_field_hides_no_accessor_from_kotlin_but_a_public_one_does() {
        // r9 #1
        let (i, t) = project(&[
            (
                "/p/Prefs.java",
                "package a;\npublic class Prefs {\n    private int count;\n    public int getCount() { return count; }\n    public void setCount(int c) { count = c; }\n    public int shown;\n    public int getShown() { return shown; }\n}\n",
            ),
            (
                "/p/U.kt",
                "package a\nfun f(p: Prefs) {\n    val n = p.count\n    p.count = 1\n    val s = p.shown\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/U.kt", "count", 1), "/p/Prefs.java:4", "the getter");
        assert_eq!(at(&r, "/p/U.kt", "count", 2), "/p/Prefs.java:5", "the setter");
        assert_eq!(at(&r, "/p/U.kt", "shown", 1), "/p/Prefs.java:6", "a public field wins");
    }

    #[test]
    fn an_unknown_receiver_reads_only_the_owners_the_file_names() {
        // r8 #6: 200 `getName` owners, one named here: one owner's file is read
        let mut files: Vec<(String, String)> = (0..200)
            .map(|k| {
                (
                    format!("/p/C{k}.java"),
                    format!("package a;\npublic class C{k} {{\n    public String getName() {{ return null; }}\n}}\n"),
                )
            })
            .collect();
        files.push((
            "/p/T.kt".into(),
            "package b\n// C7\nclass T {\n    val p = make()\n    fun f() {\n        every { p.name } answers { 1 }\n    }\n}\n".into(),
        ));
        let refs: Vec<(&str, &str)> = files.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
        let (i, t) = project(&refs);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/T.kt", "name", 1), "/p/C7.java:3");
        let read = r.c.read.borrow().iter().filter(|p| p.to_string_lossy().contains("/C")).count();
        assert_eq!(read, 1, "only C7's file");
    }

    // ---------------------------------------------------------------- review r10

    #[test]
    fn a_mixed_case_acronym_getter_resolves_for_a_typed_and_an_unknown_receiver() {
        // r10 #1: `urlString` is `getURLString`
        let (i, t) = project(&[
            (
                "/p/Prefs.java",
                "package a;\npublic class Prefs {\n    public String getURLString() { return null; }\n}\n",
            ),
            (
                "/p/U.kt",
                "package a\nfun f(p: Prefs) {\n    val s = p.urlString\n}\n",
            ),
            (
                "/p/T.kt",
                "package c\n// Prefs\nclass T {\n    val zv = make()\n    fun f() {\n        every { zv.urlString } answers { 1 }\n    }\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/U.kt", "urlString", 1), "/p/Prefs.java:3", "a typed receiver");
        assert_eq!(at(&r, "/p/T.kt", "urlString", 1), "/p/Prefs.java:3", "an unknown one");
    }

    #[test]
    fn a_candidate_file_is_walked_once_for_all_the_spellings_of_all_its_targets() {
        // r10 #3: 500 spellings, one token walk; a soft keyword is still found
        // the file spells all of them (in a comment), as a big target's candidate would
        let spelled: String = (0..499).map(|k| format!("absent{k} ")).collect();
        let user = format!("package a\n// {spelled}\nfun f(b: Box) {{\n    val n = b.value\n}}\n");
        let (i, t) = project(&[
            ("/p/Box.kt", "package a\nclass Box {\n    val value = 1\n}\n"),
            ("/p/U.kt", user.as_str()),
        ]);
        let r = Resolver::new(&i, &t);
        let f = r.file(Path::new("/p/Box.kt")).unwrap();
        let d = f.syms.decls.iter().find(|d| d.name == "value").unwrap();
        let target = (PathBuf::from("/p/Box.kt"), d.offset);
        let mut spellings: Vec<String> = (0..499).map(|k| format!("absent{k}")).collect();
        spellings.push("value".into());
        let text = r.texts.read(Path::new("/p/U.kt")).unwrap();
        NAME_WALKS.with(|n| n.set(0));
        BODY_PROBES.with(|n| n.set(0));
        let found = r.usages_with_access(
            std::slice::from_ref(&target),
            &[spellings],
            Path::new("/p/U.kt"),
            &text,
            false,
        );
        assert_eq!(NAME_WALKS.with(|n| n.get()), 1, "one walk of the tokens");
        assert_eq!(BODY_PROBES.with(|n| n.get()), 0, "no spelling was searched for in the body");
        assert_eq!(found.len(), 1, "the soft-keyword use is found: {found:?}");
    }

    #[test]
    fn a_property_reference_to_a_split_accessor_pair_has_the_same_tag_whichever_is_searched() {
        // r12 #5: `Child::count` with the getter in Base and the setter in Child
        let (i, t) = project(&[
            (
                "/p/Base.java",
                "package a;\npublic class Base {\n    public int getCount() { return 0; }\n}\n",
            ),
            (
                "/p/Child.java",
                "package a;\npublic class Child extends Base {\n    public void setCount(int c) {}\n}\n",
            ),
            ("/p/U.kt", "package a\nfun f() {\n    val r = Child::count\n}\n"),
        ]);
        let r = Resolver::new(&i, &t);
        let u = ["/p/U.kt"];
        assert_eq!(tagged(&r, "/p/Base.java", "getCount", 3, &u), ["/p/U.kt:3 B"]);
        assert_eq!(tagged(&r, "/p/Child.java", "setCount", 3, &u), ["/p/U.kt:3 B"]);
    }

    // ---------------------------------------------------------------- review r13
    // (kotlinc's own rule, JavaSyntheticPropertiesScope: a member beats a synthetic property, the
    // getter nearest the receiver is chosen and its exact setter name derived from it. The first
    // three fixtures were compiled and run with kotlinc and javac to check each outcome.)

    #[test]
    fn an_inherited_java_field_beats_a_childs_getter() {
        let (i, t) = project(&[
            ("/p/Base.java", "package a;\npublic class Base {\n    public int count;\n}\n"),
            (
                "/p/Child.java",
                "package a;\npublic class Child extends Base {\n    public int getCount() { return 5; }\n}\n",
            ),
            ("/p/U.kt", "package a\nfun f(c: Child) {\n    val n = c.count\n}\n"),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/U.kt", "count", 1), "/p/Base.java:3", "the field");
        assert!(tagged(&r, "/p/Child.java", "getCount", 3, &["/p/U.kt"]).is_empty());
    }

    #[test]
    fn the_setter_is_the_one_the_getter_names_exactly() {
        // `getURL` gives `setURL` (Base), not the child's `setUrl`
        let (i, t) = project(&[
            (
                "/p/Base.java",
                "package a;\npublic class Base {\n    public String getURL() { return null; }\n    public void setURL(String s) {}\n}\n",
            ),
            (
                "/p/Child.java",
                "package a;\npublic class Child extends Base {\n    public void setUrl(String s) {}\n}\n",
            ),
            ("/p/U.kt", "package a\nfun f(c: Child) {\n    c.url = \"x\"\n    val u = c.url\n}\n"),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/U.kt", "url", 1), "/p/Base.java:4", "the write");
        assert_eq!(at(&r, "/p/U.kt", "url", 2), "/p/Base.java:3", "the read");
        assert!(tagged(&r, "/p/Child.java", "setUrl", 3, &["/p/U.kt"]).is_empty());
    }

    #[test]
    fn a_setter_serves_the_is_spelling_beside_two_getters() {
        let (i, t) = project(&[
            (
                "/p/Flags.java",
                "package a;\npublic class Flags {\n    public boolean getEnabled() { return true; }\n    public boolean isEnabled() { return true; }\n    public void setEnabled(boolean b) {}\n}\n",
            ),
            (
                "/p/U.kt",
                "package a\nfun f(x: Flags) {\n    x.isEnabled = true\n    val e = x.isEnabled\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/U.kt", "isEnabled", 1), "/p/Flags.java:5", "the write");
        assert_eq!(at(&r, "/p/U.kt", "isEnabled", 2), "/p/Flags.java:4", "the read");
        assert_eq!(
            tagged(&r, "/p/Flags.java", "setEnabled", 5, &["/p/U.kt"]),
            ["/p/U.kt:3 W"],
            "the setter is found from its own side"
        );
    }

    #[test]
    fn a_java_getter_call_counts_the_receiver_of_a_kotlin_member_extension_property() {
        let (i, t) = project(&[
            (
                "/p/Kb.kt",
                "package a\nopen class KBase {\n    val size = 1\n}\nclass KChild : KBase() {\n    val String.size: Int get() = length\n}\n",
            ),
            (
                "/p/W.java",
                "package b;\nimport a.KChild;\nclass W {\n    void f(KChild c) {\n        c.getSize();\n        c.getSize(\"abc\");\n    }\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/W.java", "getSize", 1), "/p/Kb.kt:3", "no argument: the parent's");
        assert_eq!(at(&r, "/p/W.java", "getSize", 2), "/p/Kb.kt:6", "a String: the extension's");
    }

    // ---------------------------------------------------------------- review r14

    #[test]
    fn of_two_overloaded_java_setters_only_the_one_of_the_getters_type_is_the_property_setter() {
        // kotlinc: a broader parameter (`Object`) only when it overrides; declaration order is
        // no matter
        let (i, t) = project(&[
            (
                "/p/Prefs.java",
                "package a;\npublic class Prefs {\n    public String getTitle() { return null; }\n    public void setTitle(Object o) {}\n    public void setTitle(String s) {}\n}\n",
            ),
            (
                "/p/Rev.java",
                "package a;\npublic class Rev {\n    public String getTitle() { return null; }\n    public void setTitle(String s) {}\n    public void setTitle(Object o) {}\n}\n",
            ),
            (
                "/p/U.kt",
                "package a\nfun f(p: Prefs, r: Rev) {\n    p.title = \"dark\"\n    r.title = \"dark\"\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/U.kt", "title", 1), "/p/Prefs.java:5");
        assert_eq!(at(&r, "/p/U.kt", "title", 2), "/p/Rev.java:4");
        assert!(tagged(&r, "/p/Prefs.java", "setTitle", 4, &["/p/U.kt"]).is_empty());
    }

    #[test]
    fn java_calls_of_overloaded_extension_property_getters_go_by_the_argument_type() {
        let (i, t) = project(&[
            (
                "/p/K.kt",
                "package a\nclass K {\n    val String.size: Int get() = length\n    val Int.size: Int get() = this\n}\nclass R {\n    val Int.size: Int get() = this\n    val String.size: Int get() = length\n}\n",
            ),
            (
                "/p/W.java",
                "package b;\nimport a.K;\nimport a.R;\nclass W {\n    void f(K k, R r) {\n        k.getSize(\"abc\");\n        k.getSize(7);\n        r.getSize(\"abc\");\n        r.getSize(7);\n    }\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/W.java", "getSize", 1), "/p/K.kt:3", "K, String");
        assert_eq!(at(&r, "/p/W.java", "getSize", 2), "/p/K.kt:4", "K, Int");
        assert_eq!(at(&r, "/p/W.java", "getSize", 3), "/p/K.kt:8", "R, String");
        assert_eq!(at(&r, "/p/W.java", "getSize", 4), "/p/K.kt:7", "R, Int");
    }

    #[test]
    fn a_digit_leading_backticked_name_is_found_by_the_search() {
        // r14 #4: one predicate for the word index and the resolver's scan
        let (i, t) = project(&[
            ("/p/Util.kt", "package a\nfun `2d`() {}\n"),
            ("/p/Use.kt", "package a\nfun f() {\n    `2d`()\n}\n"),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(usages_of(&r, "/p/Util.kt", "2d", 2, &["/p/Use.kt"]), ["/p/Use.kt:3"]);
    }

    // ---------------------------------------------------------------- review r15

    #[test]
    fn a_java_call_weighs_an_inherited_method_against_a_generated_accessor_by_argument_type() {
        let (i, t) = project(&[
            ("/p/Base.kt", "package a\nopen class Base {\n    fun getSize(n: Int) = n\n}\nclass Both {\n    fun getSize(n: Int) = n\n    val String.size: Int get() = length\n}\n"),
            (
                "/p/Child.kt",
                "package a\nclass Child : Base() {\n    val String.size: Int get() = length\n}\n",
            ),
            (
                "/p/W.java",
                "package b;\nimport a.Child;\nimport a.Both;\nclass W {\n    void f(Child c, Both b) {\n        c.getSize(7);\n        c.getSize(\"abc\");\n        b.getSize(7);\n        b.getSize(\"abc\");\n    }\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/W.java", "getSize", 1), "/p/Base.kt:3", "an Int: the method");
        assert_eq!(at(&r, "/p/W.java", "getSize", 2), "/p/Child.kt:3", "a String: the property");
        assert_eq!(at(&r, "/p/W.java", "getSize", 3), "/p/Base.kt:6", "the same class, an Int");
        assert_eq!(at(&r, "/p/W.java", "getSize", 4), "/p/Base.kt:7", "the same class, a String");
        assert_eq!(usages_of(&r, "/p/Base.kt", "getSize", 3, &["/p/W.java"]), ["/p/W.java:6"]);
        assert_eq!(usages_of(&r, "/p/Child.kt", "size", 3, &["/p/W.java"]), ["/p/W.java:7"]);
        assert_eq!(usages_of(&r, "/p/Base.kt", "getSize", 6, &["/p/W.java"]), ["/p/W.java:8"]);
        assert_eq!(usages_of(&r, "/p/Base.kt", "size", 7, &["/p/W.java"]), ["/p/W.java:9"]);
    }

    #[test]
    fn a_java_setter_and_its_override_are_one_candidate() {
        let (i, t) = project(&[
            (
                "/p/Base.java",
                "package a;\npublic class Base {\n    public int getCount() { return 0; }\n    public void setCount(int c) {}\n}\n",
            ),
            (
                "/p/Child.java",
                "package a;\npublic class Child extends Base {\n    @Override public void setCount(int c) {}\n}\n",
            ),
            ("/p/U.kt", "package a\nfun f(c: Child) {\n    c.count = 7\n}\n"),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/U.kt", "count", 1), "/p/Child.java:3", "the override is the setter");
    }

    // ---------------------------------------------------------------- parity table (review r2)

    /// Every use form, as `form | file:line` of what it resolves to. Run on the parent commit
    /// too: each row must match it except the rows marked new (the accessor hits).
    fn parity_rows() -> Vec<(String, String)> {
        let (i, t) = project(&[
            (
                "/p/J.java",
                "package a;\npublic class J {\n    public int count;\n    public void run() {}\n    public void on(Runnable r) {}\n    public <T> T fetch(String k) { return null; }\n    public int size() { return 0; }\n    public int getSize() { return 0; }\n    public void over(int x) {}\n    public void over(String x) {}\n    public String getName() { return null; }\n    public void setName(String n) {}\n    public int foo;\n    public int getFoo() { return 0; }\n    public static int twice(int x) { return x; }\n    public Integer getBoxed() { return 0; }\n    public void setBoxed(int b) {}\n    public int get_x() { return 0; }\n    public static void setStat(int s) {}\n    public static int getStat() { return 0; }\n    public static boolean isFlag() { return false; }\n}\n",
            ),
            (
                "/p/K.kt",
                "package a\nclass K {\n    var p: Int = 0\n    fun run() {}\n    fun on(f: () -> Unit) {}\n    fun <T> fetch(k: String): T? = null\n    fun over(x: Int) {}\n    fun over(x: String) {}\n}\nval top = 1\nfun topFun() = 2\n",
            ),
            (
                "/p/U.kt",
                "package b\nimport a.J\nimport a.K\nimport a.top as alias\nimport a.topFun as aliasFun\nimport a.K as Kay\nfun f(j: J, k: K) {\n    j.run()\n    j.on { }\n    j.fetch<String>(\"x\")\n    val r1 = j::run\n    val r2 = J::run\n    val c = j.count\n    j.count = 2\n    val s1 = j.size()\n    val s2 = j.size\n    val s3 = j::size\n    j.over(1)\n    j.over(\"s\")\n    val n1 = j.getName()\n    val n2 = j.name\n    j.name = \"x\"\n    val fo = j.foo\n    val tw = J.twice(1)\n    k.run()\n    k.on { }\n    k.fetch<String>(\"x\")\n    val r3 = k::run\n    val r4 = K::run\n    val p1 = k.p\n    k.p = 3\n    k.over(1)\n    k.over(\"s\")\n    val al = alias\n    val af = aliasFun()\n    val kc = Kay()\n    val gp = k.getP()\n}\n",
            ),
            (
                "/p/W.java",
                "package b;\nimport a.K;\nclass W {\n    void f(K k) {\n        k.run();\n        int a = k.getP();\n        k.setP(1);\n        k.over(1);\n    }\n}\n",
            ),
            (
                "/p/O.kt",
                "package a\nclass P {\n    val bar: String = \"\"\n    var foo: Int = 0\n}\nfun P.getBar(): String = bar\nfun P.setFoo(x: Int) {}\nobject Obj { val o = 1 }\n",
            ),
            (
                "/p/E.kt",
                "package b\nimport a.P\nimport a.getBar\nimport a.setFoo\nfun e(p: P, j: a.J) {\n    val g = p.getBar()\n    p.setFoo(2)\n    j.boxed = 3\n    val b = j.boxed\n    val u = j._x\n}\n",
            ),
            (
                "/p/Y.java",
                "package b;\nimport a.Obj;\nclass Y {\n    int f() { return Obj.INSTANCE.getO(); }\n}\n",
            ),
            (
                "/p/I.kt",
                "package c\nimport a.J.setStat\nimport a.J.setStat as ss\nimport a.J.getStat\nimport a.J.isFlag\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        let forms: &[(&str, &str, &str, usize)] = &[
            ("Java call j.run()", "/p/U.kt", "run", 1),
            ("Java trailing lambda j.on { }", "/p/U.kt", "on", 1),
            ("Java type args j.fetch<String>()", "/p/U.kt", "fetch", 1),
            ("Java bound ref j::run", "/p/U.kt", "run", 2),
            ("Java unbound ref J::run", "/p/U.kt", "run", 3),
            ("Java field read j.count", "/p/U.kt", "count", 1),
            ("Java field write j.count = 2", "/p/U.kt", "count", 2),
            ("Java size() call", "/p/U.kt", "size", 1),
            ("NEW Java j.size (getSize)", "/p/U.kt", "size", 2),
            ("Java ref j::size", "/p/U.kt", "size", 3),
            ("Java overload over(1)", "/p/U.kt", "over", 1),
            ("Java overload over(\"s\")", "/p/U.kt", "over", 2),
            ("Java getter call getName()", "/p/U.kt", "getName", 1),
            ("NEW Java property read j.name", "/p/U.kt", "name", 1),
            ("NEW Java property write j.name =", "/p/U.kt", "name", 2),
            ("Java field beats getter j.foo", "/p/U.kt", "foo", 1),
            ("Java static J.twice", "/p/U.kt", "twice", 1),
            ("Kotlin call k.run()", "/p/U.kt", "run", 4),
            ("Kotlin trailing lambda k.on { }", "/p/U.kt", "on", 2),
            ("Kotlin type args k.fetch<String>()", "/p/U.kt", "fetch", 2),
            ("Kotlin bound ref k::run", "/p/U.kt", "run", 5),
            ("NEW Kotlin unbound ref K::run", "/p/U.kt", "run", 6),
            ("Kotlin property read k.p", "/p/U.kt", "p", 1),
            ("Kotlin property write k.p = 3", "/p/U.kt", "p", 2),
            ("Kotlin overload over(1)", "/p/U.kt", "over", 3),
            ("Kotlin overload over(\"s\")", "/p/U.kt", "over", 4),
            ("import alias of a property", "/p/U.kt", "alias", 2),
            ("import alias of a function", "/p/U.kt", "aliasFun", 2),
            ("import alias of a class", "/p/U.kt", "Kay", 2),
            ("Kotlin k.getP() (no Kotlin accessor)", "/p/U.kt", "getP", 1),
            ("Java call of Kotlin fun k.run()", "/p/W.java", "run", 1),
            (
                "NEW Java k.getP() (Kotlin property)",
                "/p/W.java",
                "getP",
                1,
            ),
            (
                "NEW Java k.setP(1) (Kotlin property)",
                "/p/W.java",
                "setP",
                1,
            ),
            ("Java overload of Kotlin k.over(1)", "/p/W.java", "over", 1),
            (
                "Kotlin extension p.getBar() beside val bar",
                "/p/E.kt",
                "getBar",
                2,
            ),
            (
                "Kotlin extension p.setFoo(2) beside var foo",
                "/p/E.kt",
                "setFoo",
                2,
            ),
            (
                "NEW Java setBoxed(int) for Integer getBoxed: j.boxed =",
                "/p/E.kt",
                "boxed",
                1,
            ),
            ("NEW Java Integer getBoxed: j.boxed", "/p/E.kt", "boxed", 2),
            ("NEW Java get_x() as j._x", "/p/E.kt", "_x", 1),
            (
                "NEW Java Obj.INSTANCE (Kotlin object)",
                "/p/Y.java",
                "INSTANCE",
                1,
            ),
            (
                "NEW Java Obj.INSTANCE.getO() (Kotlin object property)",
                "/p/Y.java",
                "getO",
                1,
            ),
            ("Kotlin import of a Java setter", "/p/I.kt", "setStat", 1),
            ("Kotlin import of a Java setter, aliased", "/p/I.kt", "setStat", 2),
            ("Kotlin import of a Java getter", "/p/I.kt", "getStat", 1),
            ("Kotlin import of a Java isX getter", "/p/I.kt", "isFlag", 1),
        ];
        forms
            .iter()
            .map(|(form, p, n, k)| {
                let f = r.file(Path::new(p)).unwrap();
                let found = crate::refactor::occurrences(&f.text, n).len();
                assert!(found >= *k, "{form}: only {found} `{n}` in {p}");
                (form.to_string(), at(&r, p, n, *k))
            })
            .collect()
    }

    #[test]
    fn parity_table_of_use_forms() {
        let rows = parity_rows();
        for (form, got) in &rows {
            println!("PARITY | {form} | {got}");
        }
        let want = [
            "/p/J.java:4",
            "/p/J.java:5",
            "/p/J.java:6",
            "/p/J.java:4",
            "/p/J.java:4",
            "/p/J.java:3",
            "/p/J.java:3",
            "/p/J.java:7",
            "/p/J.java:8",
            "/p/J.java:7",
            "/p/J.java:9 /p/J.java:10",
            "/p/J.java:10",
            "/p/J.java:11",
            "/p/J.java:11",
            "/p/J.java:12",
            "/p/J.java:13",
            "/p/J.java:15",
            "/p/K.kt:4",
            "/p/K.kt:5",
            "/p/K.kt:6",
            "/p/K.kt:4",
            "/p/K.kt:4",
            "/p/K.kt:3",
            "/p/K.kt:3",
            "/p/K.kt:7",
            "/p/K.kt:8",
            "/p/K.kt:10 /p/K.kt:10",
            "/p/K.kt:11",
            "/p/K.kt:2",
            "-",
            "/p/K.kt:4",
            "/p/K.kt:3",
            "/p/K.kt:3",
            "/p/K.kt:7",
            "/p/O.kt:6",
            "/p/O.kt:7",
            "/p/J.java:17",
            "/p/J.java:16",
            "/p/J.java:18",
            "/p/O.kt:8",
            "/p/O.kt:8",
            "/p/J.java:19",
            "/p/J.java:19",
            "/p/J.java:20",
            "/p/J.java:21",
        ];
        let got: Vec<&str> = rows.iter().map(|(_, g)| g.as_str()).collect();
        assert_eq!(got, want);
    }

    #[test]
    fn kotlin_instance_is_the_property_and_java_instance_is_the_object() {
        let (i, t) = project(&[
            (
                "/p/R.kt",
                "package a\nobject Registry {\n    val INSTANCE: String = \"\"\n}\n",
            ),
            ("/p/U.kt", "package b\nimport a.Registry\nval x = Registry.INSTANCE\n"),
            (
                "/p/Y.java",
                "package b;\nimport a.Registry;\nclass Y {\n    Object f() { return Registry.INSTANCE; }\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/U.kt", "INSTANCE", 1), "/p/R.kt:3");
        assert_eq!(at(&r, "/p/Y.java", "INSTANCE", 1), "/p/R.kt:2");
    }

    #[test]
    fn an_import_alias_of_a_property_function_or_class_still_resolves() {
        // review r2 M1: an alias is no accessor spelling
        let (i, t) = project(&[
            (
                "/p/A.kt",
                "package a\nval foo = 1\nfun bar() = 2\nclass C\n",
            ),
            (
                "/p/B.kt",
                "package b\nimport a.foo as fooAlias\nimport a.bar as barAlias\nimport a.C as Cee\nfun f() = fooAlias + barAlias()\nval c = Cee()\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/B.kt", "fooAlias", 2), "/p/A.kt:2 /p/A.kt:2");
        assert_eq!(at(&r, "/p/B.kt", "barAlias", 2), "/p/A.kt:3");
        assert_eq!(at(&r, "/p/B.kt", "Cee", 2), "/p/A.kt:4");
    }

    #[test]
    fn a_reference_to_a_java_method_beats_a_getter_of_that_property_name() {
        // review r2 M2: `v::size` is the method size(); `v.size` the property (getSize)
        let (i, t) = project(&[
            (
                "/p/V.java",
                "package a;\npublic class V {\n    public int size() { return 0; }\n    public int getSize() { return 0; }\n}\n",
            ),
            (
                "/p/U.kt",
                "package a\nfun f(v: V) {\n    val r = v::size\n    val c = v.size()\n    val p = v.size\n    val u = V::size\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/U.kt", "size", 1), "/p/V.java:3");
        assert_eq!(at(&r, "/p/U.kt", "size", 2), "/p/V.java:3");
        assert_eq!(at(&r, "/p/U.kt", "size", 3), "/p/V.java:4");
        assert_eq!(at(&r, "/p/U.kt", "size", 4), "/p/V.java:3");
    }

    #[test]
    fn a_setter_taking_the_boxed_type_of_the_getter_is_its_setter_but_a_supertype_is_not_without_an_override() {
        // review r3 minor 7: kotlinc accepts these pairs
        let (i, t) = project(&[
            ("/p/Animal.java", "package a;\npublic class Animal {}\n"),
            (
                "/p/Dog.java",
                "package a;\npublic class Dog extends Animal {}\n",
            ),
            (
                "/p/H.java",
                "package a;\npublic class H {\n    public Dog getPet() { return null; }\n    public void setPet(Animal a) {}\n    public int getAge() { return 0; }\n    public void setAge(Integer a) {}\n    public Dog getOther() { return null; }\n    public void setOther(String s) {}\n}\n",
            ),
            (
                "/p/U.kt",
                "package a\nfun f(h: H) {\n    h.pet = Dog()\n    h.age = 1\n    h.other = \"x\"\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        // (kotlinc's `isGoodSetMethod`: a broader parameter only when the method overrides one
        // above it, so `setPet(Animal)` is no setter of the `Dog` property here)
        assert_eq!(at(&r, "/p/U.kt", "pet", 1), "-");
        assert_eq!(at(&r, "/p/U.kt", "age", 1), "/p/H.java:6");
        assert_eq!(at(&r, "/p/U.kt", "other", 1), "-", "a String is no Dog");
    }

    #[test]
    fn a_reference_to_a_property_with_only_a_getter_reads_it() {
        // review r3 minor 9: `Prefs::url` cannot write
        let (i, t) = project(&[
            ("/p/Prefs.java", PREFS),
            (
                "/p/U.kt",
                "package a\nval r = Prefs::url\nval w = Prefs::pendingAttempt\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(
            tagged(&r, "/p/Prefs.java", "getURL", 7, &["/p/U.kt"]),
            ["/p/U.kt:2 R"]
        );
        assert_eq!(
            tagged(&r, "/p/Prefs.java", "getPendingAttempt", 3, &["/p/U.kt"]),
            ["/p/U.kt:3 B"]
        );
    }

    #[test]
    fn when_the_accessor_names_reach_no_use_the_name_resolves_as_without_them() {
        // review r3 M1 safety net: a write to a getter-only Java property is no use of the
        // getter; the Kotlin extension property of that name is what it means
        let (i, t) = project(&[
            ("/p/Prefs.java", PREFS),
            (
                "/p/X.kt",
                "package a\nvar Prefs.url: String\n    get() = \"\"\n    set(v) {}\nfun f(p: Prefs) {\n    p.url = \"x\"\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/X.kt", "url", 2), "/p/X.kt:2");
    }

    // ---------------------------------------------------------------- review r16

    #[test]
    fn goto_uses_kotlin_extension_when_java_getter_is_package_private() {
        // kotlinc makes no synthetic property of an accessor the use cannot call: a Kotlin
        // extension in another package applies instead; the same package keeps the getter
        let (i, t) = project(&[
            (
                "/p/a/Prefs.java",
                "package a;\npublic class Prefs {\n    String getTitle() { return null; }\n    String note;\n    protected String getLabel() { return null; }\n    public void setTitle(String t) {}\n    String getHint() { return null; }\n}\n",
            ),
            (
                "/p/b/PrefsExtensions.kt",
                "package b\nimport a.Prefs\nval Prefs.title: String get() = \"Default\"\nval Prefs.note: String get() = \"n\"\nval Prefs.label: String get() = \"l\"\n",
            ),
            (
                "/p/b/Use.kt",
                "package b\nimport a.Prefs\nfun f(p: Prefs) = p.title + p.note + p.label\nclass Sub : Prefs() {\n    fun g() = this.label\n}\n",
            ),
            ("/p/a/Same.kt", "package a\nfun f(p: Prefs) = p.title + p.note\n"),
            (
                "/p/b/Write.kt",
                "package b\nimport a.Prefs\nfun w(p: Prefs) {\n    p.title = \"x\"\n}\nclass T {\n    val q = make()\n    fun f() = q.title\n    fun h() = q.hint\n}\n",
            ),
        ]);
        let r = Resolver::new(&i, &t);
        assert_eq!(at(&r, "/p/b/Use.kt", "title", 1), "/p/b/PrefsExtensions.kt:3");
        assert_eq!(at(&r, "/p/b/Use.kt", "note", 1), "/p/b/PrefsExtensions.kt:4", "a field");
        assert_eq!(at(&r, "/p/b/Use.kt", "label", 1), "/p/b/PrefsExtensions.kt:5");
        assert_eq!(at(&r, "/p/b/Use.kt", "label", 2), "/p/a/Prefs.java:5", "a subclass: protected");
        assert_eq!(at(&r, "/p/a/Same.kt", "title", 1), "/p/a/Prefs.java:3", "same package");
        assert_eq!(at(&r, "/p/a/Same.kt", "note", 1), "/p/a/Prefs.java:4");
        assert_eq!(at(&r, "/p/b/Write.kt", "title", 1), "/p/b/PrefsExtensions.kt:3", "a setter alone");
        assert_eq!(at(&r, "/p/b/Write.kt", "title", 2), "/p/b/PrefsExtensions.kt:3", "an unknown receiver");
        assert_eq!(at(&r, "/p/b/Write.kt", "hint", 1), "-", "an unknown receiver, no extension");
        assert_eq!(
            usages_of(&r, "/p/a/Prefs.java", "getTitle", 3, &["/p/b/Use.kt", "/p/a/Same.kt"]),
            ["/p/a/Same.kt:2"]
        );
    }

    #[test]
    fn references_include_extensions_on_library_call_results() {
        let kt = "package demo.app\nimport demo.lib.Address\nimport demo.lib.Factory\nfun Address.describe() {}\nfun use(factory: Factory) = factory.make().describe()\n";
        let (i, t) = project(&[("/p/Use.kt", kt)]);
        let r = Resolver::new(&i, &t);
        assert_eq!(usages_of(&r, "/p/Use.kt", "describe", 4, &["/p/Use.kt"]), ["/p/Use.kt:5"]);
        let path = Path::new("/p/Use.kt");
        let use_at = kt.rfind("describe").unwrap();
        let refs = r.refs_between(path, use_at, use_at + 1, &mut Vec::new());
        let earlier = vec![(path.to_path_buf(), kt.find("describe").unwrap())];
        assert_eq!(refs[0].2, Res::Decls(earlier.clone()));
        assert!(matches!(r.resolve_for_goto(&r.file(path).unwrap(), use_at), Res::Lib(call)
            if call.via.is_some() && call.fallback_decls == earlier));
    }

    #[test]
    fn a_member_of_what_a_library_call_returned_is_that_call_chained() {
        let kt = "package app\nimport demo.web.Address.Companion.toAddressOrNull\nclass Paths {\n    fun resolve(name: String) = name\n}\nfun ours(url: String, raw: String?): Boolean {\n    val home = demo.web.toAddress()\n    home.resolve(url)\n    val target = home.copyAddress()\n    val typed: Paths = Paths()\n    typed.resolve(url)\n    raw?.toAddressOrNull()?.resolve(url)\n    println(url)\n    home.port\n    return target.scheme == home.scheme\n}\n";
        let (i, t) = project(&[("/p/app/Use.kt", kt)]);
        let r = Resolver::new(&i, &t);
        let f = r.file(Path::new("/p/app/Use.kt")).unwrap();
        let lib = |needle: &str| match r.resolve_for_goto(&f, kt.find(needle).unwrap()) {
            Res::Lib(c) => c,
            other => panic!("{needle}: {other:?}"),
        };
        let res = lib("resolve(url)\n    val target");
        let origin = res.via.as_deref().unwrap();
        assert_eq!(origin.top_level.as_deref(), Some("demo.web.toAddress"));
        assert_eq!(res.args, Some(vec![vec![]]));
        let scheme = lib("scheme ==");
        assert_eq!(scheme.via.as_deref().map(|c| c.member.as_str()), Some("copyAddress"));
        assert_eq!(scheme.via.as_deref().and_then(|c| c.via.as_deref()), Some(origin));
        assert_eq!(lib("port\n").via.as_deref(), Some(origin));
        let safe = kt.find("resolve(url)\n    println").unwrap();
        assert_eq!(r.resolve_for_goto(&f, safe), r.resolve(&f, safe));
        assert_eq!(at(&r, "/p/app/Use.kt", "resolve", 3), "/p/app/Use.kt:4");
    }

    #[test]
    fn only_confirmed_seeds_start_library_chains() {
        let kt = "package demo.app\nimport demo.lib.toAddress\nimport demo.lib.makeAddress\nimport demo.lib.Factory\nfun use(api: Factory, url: String) {\n    toAddress().resolve(url)\n    makeAddress().resolve(url)\n    demo.lib.makeAddress().resolve(url)\n    api.make<String>().resolve(url)\n    (api.make()).resolve(url)\n    api.make { \"x\" }.resolve(url)\n}\n";
        let alias = "package demo.app\nimport demo.lib.Factory as Maker\nfun use(factory: Maker) = factory.make().open()\n";
        let (i, t) = project(&[("/p/Use.kt", kt), ("/p/Alias.kt", alias)]);
        let r = Resolver::new(&i, &t);
        let f = r.file(Path::new("/p/Use.kt")).unwrap();
        let sites: Vec<_> = kt.match_indices("resolve").map(|(at, _)| at).collect();
        for &at in &sites[..2] {
            assert_eq!(r.resolve_for_goto(&f, at), r.resolve(&f, at));
        }
        let Res::Lib(c) = r.resolve_for_goto(&f, sites[2]) else { panic!("no qualified chain") };
        assert_eq!(c.via.unwrap().top_level.as_deref(), Some("demo.lib.makeAddress"));
        for &at in &sites[3..] {
            let Res::Lib(c) = r.resolve_for_goto(&f, at) else { panic!("no library lookup at {at}") };
            assert_eq!(c.via.as_ref().map(|c| c.member.as_str()), Some("make"), "at {at}");
        }
        let f = r.file(Path::new("/p/Alias.kt")).unwrap();
        let at = alias.find("open()").unwrap();
        assert_eq!(r.resolve_for_goto(&f, at), r.resolve(&f, at));
    }

    #[test]
    fn an_unfinished_final_lambda_preserves_the_project_answer() {
        let kt = "package demo.app\nimport demo.lib.Factory\nimport demo.lib.Address\nfun Address.open(s: String, block: () -> Unit) {}\nfun use(api: Factory) = api.make().open(\"x\") {";
        let (i, t) = project(&[("/p/Use.kt", kt)]);
        let r = Resolver::new(&i, &t);
        let f = r.file(Path::new("/p/Use.kt")).unwrap();
        let use_at = kt.rfind("open").unwrap();
        let earlier = Res::Decls(vec![(f.path.clone(), kt.find("open").unwrap())]);
        assert_eq!(r.resolve_for_goto(&f, use_at), earlier);
    }

    #[test]
    fn a_local_used_as_a_receiver_in_a_condition_still_chains() {
        // a contract narrows only what is passed to its function (`returns(true) implies (v is T)`):
        // `a.hashCode()` / `a.toString()` in a condition (`f*`) chains; the local as an argument, under
        // a project or library extension or a property (a getter may have such a contract on its
        // receiver, Kotlin 2.2.20) keeps the earlier answer (`k*`)
        let kt = "package demo.app\nimport demo.lib.Factory\nfun Any.isOk() = true\nfun f1(api: Factory) {\n    val a = api.make()\n    if (a.hashCode() > 0) { a.open() }\n}\nfun f2(api: Factory) {\n    val a = api.make()\n    println(a.hashCode())\n    a.open()\n}\nfun f3(api: Factory) {\n    val a = api.make()\n    if (a?.hashCode() == 0) {}\n    a.open()\n}\nfun kp(api: Factory) {\n    val a = api.make()\n    if (check(a.size)) { a.open() }\n}\nfun f5(api: Factory) {\n    val a = api.make()\n    while (a.hashCode() > 0) { a.open() }\n}\nfun f7(api: Factory) {\n    val a = api.make()\n    if (a.toString().isNotEmpty()) { a.open() }\n}\nfun k1(api: Factory) {\n    val a = api.make()\n    if (check(a)) { a.open() }\n}\nfun k2(api: Factory) {\n    val a = api.make()\n    println(a)\n    a.open()\n}\nfun k3(api: Factory) {\n    val a = api.make()\n    if (a.isOk()) { a.open() }\n}\nfun k4(api: Factory) {\n    val a = api.make()\n    if (check(1, a)) { a.open() }\n}\nfun k5(api: Factory) {\n    val a = api.make()\n    if (a is Comparable<*>) { a.open() }\n}\nfun k6(api: Factory) {\n    val a = api.make()\n    if (a.isSpecial()) { a.open() }\n}\nfun k7(api: Factory) {\n    val a = api.make()\n    if (a?.isSpecial<Any>() == true) { a.open() }\n}\nfun kq(api: Factory) {\n    val a = api.make()\n    if (a.size < 3 && a.ok) { a.open() }\n}\nfun k8(api: Factory) {\n    val a = api.make()\n    if (a.equals(\"x\", ignoreCase = true)) { a.open() }\n}\nfun k9(api: Factory) {\n    val a = api.make()\n    if (a.isSpecial<((String) -> Unit)?>()) { a.open() }\n}\nfun ka(api: Factory) {\n    val a = api.make()\n    if (a.isSpecial test@ { true }) { a.open() }\n}\nfun kb(api: Factory) {\n    val a = api.make()\n    if (a.toString() { true }) { a.open() }\n}\nfun kc(api: Factory) {\n    val a = api.make()\n    if (a.size < limit) { a.open() }\n}\nfun kd(api: Factory) {\n    val a = api.make()\n    a.requireSpecial()\n    println(a.size)\n    a.open()\n}\nfun ke(api: Factory) {\n    val a = api.make()\n    if (a.toString() test@ { true }) { a.open() }\n}\nfun kf(api: Factory) {\n    val a = api.make()\n    if (a.isSpecial @Marker { true }) { a.open() }\n}\nfun kg(api: Factory) {\n    val a = api.make()\n    (a).requireSpecial()\n    println(a.size)\n    a.open()\n}\nfun kh(api: Factory) {\n    val a = api.make()\n    if (a.isSpecial static@ { true }) { a.open() }\n}\n";
        let (i, t) = project(&[("/p/Use.kt", kt)]);
        let r = Resolver::new(&i, &t);
        let f = r.file(Path::new("/p/Use.kt")).unwrap();
        let mut seen = 0;
        for (at, _) in kt.match_indices("open()") {
            let fun = &kt[kt[..at].rfind("fun ").unwrap() + 4..][..2];
            let got = r.resolve_for_goto(&f, at);
            let chained = matches!(&got, Res::Lib(c) if c.via.as_ref().is_some_and(|c| c.member == "make"));
            assert_eq!(chained, fun.starts_with('f'), "{fun}: {got:?}");
            if !chained {
                assert_eq!(got, r.resolve(&f, at), "{fun}");
            }
            seen += 1;
        }
        assert_eq!(seen, 24);
    }

    #[test]
    fn only_a_whole_library_value_is_chained() {
        let kt = "package app\nimport demo.web.Address.Companion.toAddressOrNull\nimport demo.web.Address.Companion.now\nimport demo.time.Instant\nimport demo.lib.Factory\nfun f(api: Factory, xs: List<String>, key: String, t: Instant) {\n    val u = xs.firstOrNull() ?: return\n    u.save()\n    val w = key.padStart(3)\n    w.keep()\n    val p = key to \"x\".toAddressOrNull()\n    p.second\n    val c = \"x\".toAddressOrNull() as Any\n    c.hashCode()\n    (api.maybeA() ?: api.makeB()).open()\n    val target = api.maybeA() ?: api.makeB()\n    target.open()\n    t.now()\n}\n";
        let (i, tx) = project(&[("/p/app/Use.kt", kt)]);
        let r = Resolver::new(&i, &tx);
        let f = r.file(Path::new("/p/app/Use.kt")).unwrap();
        let res = |needle: &str| r.resolve_for_goto(&f, kt.find(needle).unwrap());
        let chained = |needle: &str| matches!(res(needle), Res::Lib(c) if c.via.is_some());
        assert!(!chained("save()"), "a standard library call's value: {:?}", res("save()"));
        assert!(!chained("keep()"), "a standard library call's value: {:?}", res("keep()"));
        assert!(!chained("second"), "a pair, not the call inside it: {:?}", res("second"));
        assert!(!chained("hashCode"), "a cast: {:?}", res("hashCode"));
        for (at, _) in kt.match_indices("open()") {
            assert!(!matches!(r.resolve_for_goto(&f, at), Res::Lib(c) if c.via.is_some()), "at {at}");
        }
        // a typed library receiver keeps its class, whatever the file imports by that name
        match res("now()") {
            Res::Lib(c) => assert_eq!((c.class.as_str(), c.qualified.as_deref()), ("Instant", Some("demo.time.Instant"))),
            other => panic!("{other:?}"),
        }
    }
}
