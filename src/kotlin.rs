//! Finds declarations in a Kotlin (or, for classes only, Java) file from the token stream.
//! Tree-sitter grammars misread `@Preview(...) private fun`, which Compose code uses everywhere,
//! so this scanner works on tokens and brace depth and never gives up on bad code.

use crate::lexer::{Tok, Token, lex};
use std::ops::Range;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Class,
    Interface,
    Object,
    Enum,
    Fun,
    Property,
    TypeAlias,
}

impl Kind {
    pub fn is_type(self) -> bool {
        matches!(
            self,
            Kind::Class | Kind::Interface | Kind::Object | Kind::Enum | Kind::TypeAlias
        )
    }
    pub fn label(self) -> &'static str {
        match self {
            Kind::Class => "class",
            Kind::Interface => "interface",
            Kind::Object => "object",
            Kind::Enum => "enum",
            Kind::Fun => "fun",
            Kind::Property => "val",
            Kind::TypeAlias => "typealias",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Param {
    pub name: String,
    pub ty: String,
    pub has_default: bool,
    /// `Some(true)` for a `var` constructor parameter, `Some(false)` for `val`.
    pub mutable: Option<bool>,
    /// A Kotlin `vararg` parameter, or a Java `T...` one.
    pub vararg: bool,
    /// Byte offset of the name (fits the padding after the three flags: no extra memory).
    pub offset: u32,
}

#[derive(Clone, Debug)]
pub struct Decl {
    pub name: String,
    pub kind: Kind,
    pub container: Option<Atom>,
    /// Every class around it, outermost first (`A.Z` in `class A { class Z { .. } }`).
    pub outer: Option<Atom>,
    /// Byte offset of the name.
    pub offset: usize,
    pub annotations: Vec<Atom>,
    pub modifiers: Vec<Atom>,
    pub params: Vec<Param>,
    /// Return type of a fun, or the declared type of a property.
    pub ty: String,
    /// `var` property.
    pub mutable: bool,
    /// Byte range of a fun body, including braces or the `=` expression.
    pub body: Option<Range<usize>>,
    /// Direct supertypes of a class, simple names (`: Base(), Api` / `extends Base implements Api`).
    pub supers: Vec<String>,
}

impl Decl {
    pub fn has_modifier(&self, m: &str) -> bool {
        self.modifiers.iter().any(|x| &**x == m)
    }
    pub fn has_annotation(&self, name: &str) -> bool {
        self.annotations.iter().any(|a| &**a == name)
    }
    pub fn is_composable(&self) -> bool {
        self.kind == Kind::Fun && self.has_annotation("Composable")
    }
    /// `@Preview` or a multipreview such as `@PreviewLightDark` / `@PreviewScreenSizes`.
    pub fn is_preview(&self) -> bool {
        self.kind == Kind::Fun
            && self.annotations.iter().any(|a| {
                a.starts_with("Preview") || a.ends_with("Preview") || a.ends_with("Previews")
            })
    }
}

/// A shared, immutable string: names that repeat across declarations and files (imports,
/// modifiers, annotations, container names) are stored once.
pub type Atom = std::sync::Arc<str>;

#[derive(Clone, Debug, Default)]
pub struct FileSyms {
    pub package: String,
    pub imports: Vec<Atom>,
    pub decls: Vec<Decl>,
    /// `Name { … }` lambdas passed or assigned where a value goes (`= Name {`, `(Name {`): the
    /// implementations of a `fun interface` named `Name`. Name and offset.
    pub sams: Vec<(Atom, usize)>,
}

const MODIFIERS: &[&str] = &[
    "abstract",
    "annotation",
    "companion",
    "const",
    "crossinline",
    "data",
    "enum",
    "external",
    "final",
    "infix",
    "inline",
    "inner",
    "internal",
    "lateinit",
    "noinline",
    "open",
    "operator",
    "override",
    "private",
    "protected",
    "public",
    "sealed",
    "static",
    "suspend",
    "tailrec",
    "value",
];

const DECL_START: &[&str] = &[
    "class",
    "constructor",
    "fun",
    "init",
    "interface",
    "object",
    "typealias",
    "val",
    "var",
];

struct Scanner<'a> {
    src: &'a str,
    t: Vec<Token>,
    i: usize,
}

impl<'a> Scanner<'a> {
    fn text(&self, i: usize) -> &'a str {
        self.t.get(i).map_or("", |t| &self.src[t.range.clone()])
    }
    fn is(&self, i: usize, s: &str) -> bool {
        self.text(i) == s
    }
    fn kind(&self, i: usize) -> Option<Tok> {
        self.t.get(i).map(|t| t.kind)
    }
    fn newline_before(&self, i: usize) -> bool {
        i == 0
            || i >= self.t.len()
            || self.src[self.t[i - 1].range.end..self.t[i].range.start].contains('\n')
    }
    /// An identifier, or a soft keyword used as a name (`get`, `value`, `data`).
    fn is_name(&self, i: usize) -> bool {
        self.kind(i) == Some(Tok::Ident)
            || (self.kind(i) == Some(Tok::Keyword)
                && !matches!(
                    self.text(i),
                    "fun" | "val" | "var" | "class" | "this" | "super"
                ))
    }
    /// A token that can only begin a new declaration.
    fn starts_decl(&self, i: usize) -> bool {
        let w = self.text(i);
        self.kind(i) == Some(Tok::Annotation)
            || MODIFIERS.contains(&w)
            || DECL_START.contains(&w)
            || self.soft_modifier(i)
    }
    /// Kotlin Multiplatform's `expect` / `actual`: soft keywords, so only a modifier when a
    /// declaration follows (`actual fun`, `expect class`, `actual typealias`); a variable named
    /// `actual` (`assertEquals(expected, actual)`) stays a name.
    fn soft_modifier(&self, i: usize) -> bool {
        matches!(self.text(i), "expect" | "actual")
            && self.t.get(i + 1).is_some_and(|_| {
                let n = self.text(i + 1);
                MODIFIERS.contains(&n)
                    || DECL_START.contains(&n)
                    || matches!(n, "expect" | "actual")
            })
    }
    /// Index just past the bracket that closes the one at `i` (`(`, `[`, `{` or `<`).
    fn skip_balanced(&self, i: usize) -> usize {
        let open = self.text(i);
        let close = match open {
            "(" => ")",
            "[" => "]",
            "{" => "}",
            _ => ">",
        };
        let mut depth = 0i32;
        let mut j = i;
        while j < self.t.len() {
            let w = self.text(j);
            if w == open {
                depth += 1;
            } else if w == close && !(open == "<" && self.is(j - 1, "-")) {
                depth -= 1;
                if depth == 0 {
                    return j + 1;
                }
            } else if open == "<" && (w == "{" || w == "=" || w == ";") {
                return j; // a less-than sign, not a type list
            }
            j += 1;
        }
        j
    }
    /// End of an expression (property initializer or `= expr` body): the next declaration on a new line,
    /// a `;`, or the `}` that closes the container.
    fn skip_expr(&self, mut j: usize) -> usize {
        let mut depth = 0i32;
        while j < self.t.len() {
            let w = self.text(j);
            if depth == 0
                && (w == "}"
                    || w == ";"
                    || (self.newline_before(j) && self.starts_decl(j) && !self.object_expr(j)))
            {
                return j;
            }
            match w {
                "(" | "[" | "{" => depth += 1,
                ")" | "]" | "}" => depth -= 1,
                _ => {}
            }
            j += 1;
        }
        j
    }
    /// `object` at token `j` starts an object expression (`object : Runnable {`, `object {`),
    /// not a declaration: only a declaration has a name after it. kotlinc 2.1.20 on
    /// ```text
    /// val limit = 1
    /// object Dimens { val x = "Dimens.x" }
    /// val r =
    ///     object : Runnable { override fun run() { println("anonymous run") } }
    /// fun main() { println(Dimens.x); println(limit); r.run() }
    /// ```
    /// prints Dimens.x, 1, anonymous run.
    fn object_expr(&self, j: usize) -> bool {
        self.is(j, "object") && !self.is_name(j + 1)
    }
    fn dotted(&mut self) -> String {
        let mut s = String::new();
        while matches!(self.kind(self.i), Some(Tok::Ident | Tok::Keyword))
            || self.is(self.i, ".")
            || self.is(self.i, "*")
        {
            if self.i > 0 && self.newline_before(self.i) && !s.is_empty() {
                break;
            }
            s.push_str(self.text(self.i));
            self.i += 1;
        }
        s
    }
    /// Text of tokens `a..b`, with single spaces dropped around punctuation.
    fn join(&self, a: usize, b: usize) -> String {
        if a >= b || a >= self.t.len() {
            return String::new();
        }
        let b = b.min(self.t.len());
        self.src[self.t[a].range.start..self.t[b - 1].range.end]
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }
    /// Parses the parameter list whose `(` is at `self.i`; leaves `self.i` after `)`.
    fn params(&mut self) -> Vec<Param> {
        let end = self.skip_balanced(self.i);
        let mut out = Vec::new();
        let mut j = self.i + 1;
        while j < end.saturating_sub(1) {
            // one parameter runs to the next comma at depth 0
            let mut k = j;
            let mut depth = 0;
            // `<` `>` nest only in the type: not the `>` of `->`, not a `<` in a default value
            let mut in_type = true;
            while k < end - 1 {
                match self.text(k) {
                    "(" | "[" | "{" => depth += 1,
                    "<" if in_type => depth += 1,
                    ")" | "]" | "}" => depth -= 1,
                    ">" if in_type && !self.is(k.wrapping_sub(1), "-") => depth -= 1,
                    "=" if depth == 0 && !self.is(k + 1, ">") => in_type = false,
                    "," if depth == 0 => break,
                    _ => {}
                }
                k += 1;
            }
            let mut p = Param::default();
            let mut m = j;
            while m < k
                && (self.kind(m) == Some(Tok::Annotation)
                    || (self.kind(m) == Some(Tok::Keyword) && !self.is(m + 1, ":")))
            {
                match self.text(m) {
                    "val" => p.mutable = Some(false),
                    "var" => p.mutable = Some(true),
                    "vararg" => p.vararg = true,
                    _ => {}
                }
                if self.kind(m) == Some(Tok::Annotation) && self.is(m + 1, "(") {
                    m = self.skip_balanced(m + 1);
                } else {
                    m += 1;
                }
            }
            if self.is_name(m) {
                p.name = self.text(m).trim_matches('`').to_string();
                p.offset = self.t[m].range.start as u32;
                let eq = (m..k).find(|&q| self.is(q, "=") && !self.is(q + 1, ">"));
                if self.is(m + 1, ":") {
                    p.ty = self.join(m + 2, eq.unwrap_or(k));
                }
                p.has_default = eq.is_some();
                out.push(p);
            }
            j = k + 1;
        }
        self.i = end;
        out
    }
}

/// The names of the open class bodies, outermost first.
fn open_classes(frames: &[Option<Option<Atom>>]) -> impl Iterator<Item = &str> {
    frames.iter().filter_map(|f| f.as_ref()?.as_deref())
}

/// The names of the classes around a declaration as one name (`A.Z`).
fn outer<'a>(names: impl Iterator<Item = &'a str>) -> Option<Atom> {
    let v: Vec<_> = names.collect();
    (!v.is_empty()).then(|| v.join(".").into())
}

pub fn scan(src: &str) -> FileSyms {
    let t: Vec<Token> = lex(src)
        .into_iter()
        .filter(|t| t.kind != Tok::Comment)
        .collect();
    let mut s = Scanner { src, t, i: 0 };
    let mut out = FileSyms::default();
    // Brace frames: Some(container) for a body that holds members, None for code blocks.
    let mut frames: Vec<Option<Option<Atom>>> = Vec::new();
    let mut pending_body: Option<Atom> = None;
    let mut annotations: Vec<Atom> = Vec::new();
    let mut modifiers: Vec<Atom> = Vec::new();
    // enum bodies: open `(` as (frame depth, decl count, end offset), and the entries made in open
    // bodies as (frame depth, decl index)
    let mut parens: Vec<(usize, usize, usize)> = Vec::new();
    let mut entries: Vec<(usize, usize)> = Vec::new();

    while s.i < s.t.len() {
        let recording = frames.last().is_none_or(|f| f.is_some());
        let container = frames.iter().rev().find_map(|f| f.clone()).flatten();
        let w = s.text(s.i);
        let kind = s.kind(s.i);

        if kind == Some(Tok::Annotation) {
            let name = w.trim_start_matches('@');
            let name: Atom = name.rsplit('.').next().unwrap_or(name).into();
            let glued =
                s.t.get(s.i + 1)
                    .is_some_and(|n| n.range.start == s.t[s.i].range.end);
            s.i += 1;
            if s.is(s.i, ":") && glued {
                if s.is(s.i + 1, "[") {
                    s.i = s.skip_balanced(s.i + 1); // @field:[Volatile Transient]
                } else {
                    s.i += 2; // @file:JvmName / @get:Rule use-site targets
                    while s.is(s.i, ".") && matches!(s.kind(s.i + 1), Some(Tok::Ident | Tok::Keyword)) {
                        s.i += 2; // @get:kotlin.Deprecated
                    }
                }
            }
            if s.is(s.i, "(") {
                let after = s.skip_balanced(s.i);
                // `@Suppress ("x") private val`: spaced arguments, where a declaration goes on after them
                let declaration = s.kind(after) == Some(Tok::Annotation)
                    || MODIFIERS.contains(&s.text(after))
                    || matches!(s.text(after), "fun" | "val" | "var" | "class" | "interface" | "object" | "typealias" | "constructor");
                if s.t[s.i].range.start == s.t[s.i - 1].range.end || declaration {
                    s.i = after;
                }
            }
            annotations.push(name);
            continue;
        }
        match w {
            "{" => {
                frames.push(pending_body.take().map(Some));
                s.i += 1;
                continue;
            }
            "}" => {
                frames.pop();
                // both lists go by depth upward: a closed body's marks and entries are at their ends
                while parens.last().is_some_and(|&(d, ..)| d > frames.len()) {
                    parens.pop();
                }
                while entries.last().is_some_and(|&(d, _)| d > frames.len()) {
                    entries.pop(); // a closed body's entries stay
                }
                pending_body = None;
                s.i += 1;
                continue;
            }
            _ => {}
        }
        if !recording {
            s.i += 1;
            continue;
        }
        if MODIFIERS.contains(&w) && kind == Some(Tok::Keyword) || s.soft_modifier(s.i) {
            modifiers.push(w.into());
            s.i += 1;
            continue;
        }
        let prev = if s.i > 0 { s.text(s.i - 1) } else { "" };
        match w {
            "package" if frames.is_empty() => {
                s.i += 1;
                out.package = s.dotted();
            }
            "import" if frames.is_empty() => {
                s.i += 1;
                out.imports.push(s.dotted().into());
            }
            "class" | "interface" | "object" if prev != ":" && prev != "." => {
                let decl_kw = w;
                s.i += 1;
                let name = if s.kind(s.i) == Some(Tok::Ident) {
                    let n = s.text(s.i).to_string();
                    s.i += 1;
                    Some(n)
                } else if decl_kw == "object" && modifiers.iter().any(|m| &**m == "companion") {
                    Some("Companion".to_string())
                } else {
                    None // object expression
                };
                let Some(name) = name else {
                    annotations.clear();
                    modifiers.clear();
                    continue;
                };
                let offset = s.t[s.i - 1].range.start;
                if s.is(s.i, "<") {
                    s.i = s.skip_balanced(s.i);
                }
                // `private constructor(` / `@Inject constructor(` on the header line, also on later
                // lines over any annotations (with arguments) and modifiers:
                // `class Vm\n@VisibleForTesting\n@Inject\ninternal constructor(`; anything else
                // (`{`, `}`, `;`, a declaration keyword, the end) means no constructor comes
                let ctor_ahead = {
                    let mut k = s.i;
                    loop {
                        if s.kind(k) == Some(Tok::Annotation) {
                            k += 1;
                            if s.is(k, "(") {
                                k = s.skip_balanced(k);
                            }
                        } else if MODIFIERS.contains(&s.text(k)) {
                            k += 1;
                        } else {
                            break s.is(k, "constructor");
                        }
                    }
                };
                while (!s.newline_before(s.i) || ctor_ahead)
                    && (s.kind(s.i) == Some(Tok::Annotation)
                        || MODIFIERS.contains(&s.text(s.i))
                        || s.is(s.i, "constructor"))
                {
                    // Hilt / Dagger: `@Inject constructor` marks the class as injectable,
                    // `@AssistedInject constructor` as built by its factory
                    if matches!(s.text(s.i), "@Inject" | "@AssistedInject") {
                        annotations.push(s.text(s.i)[1..].into());
                    }
                    let annotation = s.kind(s.i) == Some(Tok::Annotation);
                    s.i += 1; // private constructor / @Inject constructor
                    if annotation && ctor_ahead && s.is(s.i, "(") {
                        s.i = s.skip_balanced(s.i); // @Named("a") constructor
                    }
                }
                let params = if s.is(s.i, "(") {
                    s.params()
                } else {
                    Vec::new()
                };
                let kind = match decl_kw {
                    "interface" => Kind::Interface,
                    "object" => Kind::Object,
                    _ if modifiers.iter().any(|m| &**m == "enum") => Kind::Enum,
                    _ => Kind::Class,
                };
                for p in params.iter().filter(|p| p.mutable.is_some()) {
                    out.decls.push(Decl {
                        name: p.name.clone(),
                        kind: Kind::Property,
                        container: Some(name.as_str().into()),
                        outer: outer(open_classes(&frames).chain([name.as_str()])),
                        offset: p.offset as usize,
                        annotations: Vec::new(),
                        modifiers: Vec::new(),
                        params: Vec::new(),
                        ty: p.ty.clone(),
                        mutable: p.mutable == Some(true),
                        body: None,
                        supers: Vec::new(),
                    });
                }
                out.decls.push(Decl {
                    name: name.clone(),
                    kind,
                    container: container.clone(),
                    outer: outer(open_classes(&frames)),
                    offset,
                    annotations: std::mem::take(&mut annotations),
                    modifiers: std::mem::take(&mut modifiers),
                    params,
                    ty: String::new(),
                    mutable: false,
                    body: None,
                    supers: Vec::new(),
                });
                // the header (supertypes, where clause) runs until the body brace or the next declaration
                let class_idx = out.decls.len() - 1;
                let mut depth = 0;
                let (mut in_supers, mut delegate) = (false, false);
                let mut supers = Vec::new();
                while s.i < s.t.len() {
                    let x = s.text(s.i);
                    if depth == 0
                        && (x == "{"
                            || x == "}"
                            || x == ";"
                            || (s.newline_before(s.i) && s.starts_decl(s.i)))
                    {
                        break;
                    }
                    match x {
                        "(" | "<" => depth += 1,
                        ">" if s.is(s.i - 1, "-") => {}
                        ")" | ">" => depth -= 1,
                        ":" | "extends" | "implements" if depth == 0 => in_supers = true,
                        "where" if depth == 0 => in_supers = false,
                        "by" if depth == 0 => delegate = true,
                        "," if depth == 0 => delegate = false,
                        _ if depth == 0
                            && in_supers
                            && !delegate
                            && s.kind(s.i) == Some(Tok::Ident)
                            && !s.is(s.i + 1, ".") =>
                        {
                            supers.push(x.trim_matches('`').to_string());
                        }
                        _ => {}
                    }
                    s.i += 1;
                }
                out.decls[class_idx].supers = supers;
                if s.is(s.i, "{") {
                    pending_body = Some(name.into());
                }
            }
            "fun" if s.is(s.i + 1, "interface") => {
                modifiers.push(w.into());
                s.i += 1;
            }
            "fun" => {
                s.i += 1;
                if s.is(s.i, "<") {
                    s.i = s.skip_balanced(s.i);
                }
                let mut name_i = None;
                while s.i < s.t.len() && !s.is(s.i, "(") && !s.is(s.i, "{") {
                    if s.is(s.i, "<") {
                        s.i = s.skip_balanced(s.i);
                        continue;
                    }
                    if s.is_name(s.i) {
                        name_i = Some(s.i);
                    }
                    s.i += 1;
                }
                let Some(ni) = name_i.filter(|_| s.is(s.i, "(")) else {
                    annotations.clear();
                    modifiers.clear();
                    continue; // broken code
                };
                let params = s.params();
                let mut ty = String::new();
                if s.is(s.i, ":") {
                    let a = s.i + 1;
                    let mut depth = 0;
                    while s.i < s.t.len() {
                        let x = s.text(s.i);
                        if depth == 0
                            && (x == "{"
                                || x == "="
                                || x == "where"
                                || x == "}"
                                || (s.newline_before(s.i) && s.starts_decl(s.i)))
                        {
                            break;
                        }
                        match x {
                            "(" | "<" => depth += 1,
                            ">" if s.is(s.i - 1, "-") => {} // the arrow of a function type
                            ")" | ">" => depth -= 1,
                            _ => {}
                        }
                        s.i += 1;
                    }
                    ty = s.join(a, s.i);
                }
                if s.is(s.i, "where") {
                    while s.i < s.t.len()
                        && !s.is(s.i, "{")
                        && !s.is(s.i, "=")
                        && !(s.newline_before(s.i) && s.starts_decl(s.i))
                    {
                        s.i += 1;
                    }
                }
                let body = if s.is(s.i, "{") {
                    let a = s.t[s.i].range.start;
                    s.i = s.skip_balanced(s.i);
                    Some(a..s.t[s.i - 1].range.end)
                } else if s.is(s.i, "=") {
                    let a = s.t[s.i].range.start;
                    let end = s.skip_expr(s.i + 1);
                    s.i = end;
                    Some(a..s.t.get(end - 1).map_or(src.len(), |t| t.range.end))
                } else {
                    None
                };
                out.decls.push(Decl {
                    name: s.text(ni).trim_matches('`').to_string(),
                    kind: Kind::Fun,
                    container: container.clone(),
                    outer: outer(open_classes(&frames)),
                    offset: s.t[ni].range.start,
                    annotations: std::mem::take(&mut annotations),
                    modifiers: std::mem::take(&mut modifiers),
                    params,
                    ty,
                    mutable: false,
                    body,
                    supers: Vec::new(),
                });
            }
            "val" | "var" => {
                let mutable = w == "var";
                s.i += 1;
                if s.is(s.i, "<") {
                    s.i = s.skip_balanced(s.i);
                }
                let mut name_i = None;
                while s.i < s.t.len()
                    && !matches!(
                        s.text(s.i),
                        ":" | "=" | "by" | "{" | "}" | ";" | "(" | "get" | "set"
                    )
                    && !(name_i.is_some() && s.newline_before(s.i))
                {
                    if s.is_name(s.i) {
                        name_i = Some(s.i);
                    }
                    s.i += 1;
                }
                let mut ty = String::new();
                if s.is(s.i, ":") {
                    let a = s.i + 1;
                    let mut depth = 0;
                    while s.i < s.t.len() {
                        let x = s.text(s.i);
                        if depth == 0
                            && (matches!(x, "=" | "by" | "{" | "}" | ";")
                                || (s.i > a && s.newline_before(s.i)))
                        {
                            break;
                        }
                        match x {
                            "(" | "<" => depth += 1,
                            ">" if s.is(s.i - 1, "-") => {} // the arrow of a function type
                            ")" | ">" => depth -= 1,
                            _ => {}
                        }
                        s.i += 1;
                    }
                    ty = s.join(a, s.i);
                }
                if s.is(s.i, "=") || s.is(s.i, "by") {
                    s.i = s.skip_expr(s.i + 1);
                }
                if let Some(ni) = name_i {
                    out.decls.push(Decl {
                        name: s.text(ni).trim_matches('`').to_string(),
                        kind: Kind::Property,
                        container: container.clone(),
                        outer: outer(open_classes(&frames)),
                        offset: s.t[ni].range.start,
                        annotations: std::mem::take(&mut annotations),
                        modifiers: std::mem::take(&mut modifiers),
                        params: Vec::new(),
                        ty,
                        mutable,
                        body: None,
                        supers: Vec::new(),
                    });
                }
                annotations.clear();
                modifiers.clear();
            }
            "typealias" => {
                s.i += 1;
                if s.kind(s.i) == Some(Tok::Ident) {
                    out.decls.push(Decl {
                        name: s.text(s.i).to_string(),
                        kind: Kind::TypeAlias,
                        container: container.clone(),
                        outer: outer(open_classes(&frames)),
                        offset: s.t[s.i].range.start,
                        annotations: std::mem::take(&mut annotations),
                        modifiers: std::mem::take(&mut modifiers),
                        params: Vec::new(),
                        ty: String::new(),
                        mutable: false,
                        body: None,
                        supers: Vec::new(),
                    });
                }
            }
            _ => {
                // an entry's arguments hold no entries: `Fast("f", listOf(0, 11), 130)`. The scan moves as
                // before; entries made inside a `( )` on one line are taken back at its `)`. An unclosed `(`,
                // or a `)` lines below or after a `;` (maybe a stray one under an unclosed `(`), takes
                // nothing back; a `;` and the body's `}` drop the marks.
                let depth = frames.len();
                while w == ";" && parens.last().is_some_and(|&(d, ..)| d == depth) {
                    parens.pop();
                }
                if w == ")"
                    && parens.last().is_some_and(|&(d, ..)| d == depth)
                    && let Some((_, mark, open)) = parens.pop()
                    && !s.src[open..s.t[s.i].range.start].contains('\n')
                {
                    while entries.last().is_some_and(|&(_, e)| e >= mark) {
                        out.decls.remove(entries.pop().unwrap().1);
                    }
                }
                let in_enum = (kind == Some(Tok::Ident) || w == "(")
                    && container
                        .as_ref()
                        .is_some_and(|c| out.decls.iter().any(|d| *d.name == **c && d.kind == Kind::Enum));
                if in_enum && w == "(" {
                    parens.push((depth, out.decls.len(), s.t[s.i].range.end));
                }
                // enum entries: `A, B, C;` directly inside an enum body
                if kind == Some(Tok::Ident)
                    && in_enum
                    && let Some(c) = &container
                    && matches!(prev, "{" | ",")
                {
                    entries.push((frames.len(), out.decls.len()));
                    out.decls.push(Decl {
                        name: w.to_string(),
                        kind: Kind::Property,
                        container: Some(c.clone()),
                        outer: outer(open_classes(&frames)),
                        offset: s.t[s.i].range.start,
                        annotations: Vec::new(),
                        modifiers: Vec::new(),
                        params: Vec::new(),
                        ty: c.to_string(),
                        mutable: false,
                        body: None,
                        supers: Vec::new(),
                    });
                }
                annotations.clear();
                modifiers.clear();
                s.i += 1;
            }
        }
    }
    // bodies are skipped above, so the lambdas are found in a pass of their own
    for i in 1..s.t.len().saturating_sub(1) {
        let w = s.text(i);
        let prev = s.text(i - 1);
        if s.kind(i) == Some(Tok::Ident)
            && w.starts_with(char::is_uppercase)
            && s.is(i + 1, "{")
            && (matches!(prev, "=" | "(" | "," | "return")
                || prev == ">" && i > 1 && s.is(i - 2, "-"))
        {
            out.sams.push((w.into(), s.t[i].range.start));
        }
    }
    out
}

#[cfg(test)]
thread_local! {
    /// How many files this thread scanned (tests: where and when scans happen).
    pub static SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Declarations of a file by its language: a Java file also gets its fields, methods and
/// `@Inject` constructors (the Kotlin scanner finds only its classes).
pub fn scan_file(path: &std::path::Path, src: &str) -> FileSyms {
    #[cfg(test)]
    SCANS.with(|n| n.set(n.get() + 1));
    let mut f = scan(src);
    if path.extension().is_some_and(|e| e == "java") {
        java_members(src, &mut f);
    }
    f
}

const JAVA_MODIFIERS: &[&str] = &[
    "public",
    "private",
    "protected",
    "static",
    "final",
    "abstract",
    "synchronized",
    "native",
    "transient",
    "volatile",
    "default",
    "strictfp",
];

/// Fields, methods and `@Inject` constructors directly inside Java class bodies.
fn java_members(src: &str, out: &mut FileSyms) {
    let t: Vec<Token> = lex(src)
        .into_iter()
        .filter(|t| t.kind != Tok::Comment)
        .collect();
    let s = Scanner { src, t, i: 0 };
    // Some(class) for a class body, None for any other block
    let mut frames: Vec<Option<String>> = Vec::new();
    let mut header: Option<String> = None;
    let mut start = true;
    let mut i = 0;
    let mut found = Vec::new();
    while i < s.t.len() {
        let w = s.text(i);
        match w {
            "{" => {
                frames.push(header.take());
                start = true;
                i += 1;
                continue;
            }
            "}" | ";" => {
                if w == "}" {
                    frames.pop();
                }
                start = true;
                i += 1;
                continue;
            }
            _ => {}
        }
        if matches!(w, "class" | "interface" | "enum")
            && s.kind(i + 1) == Some(Tok::Ident)
            && (i == 0 || !s.is(i - 1, "."))
        {
            header = Some(s.text(i + 1).to_string());
            i += 2;
            continue;
        }
        let class = match frames.last() {
            Some(Some(c)) if header.is_none() && start => c.clone(),
            _ => {
                i += 1;
                continue;
            }
        };
        start = false;
        let (mut annotations, mut modifiers): (Vec<Atom>, Vec<Atom>) = (Vec::new(), Vec::new());
        let mut j = i;
        loop {
            if s.kind(j) == Some(Tok::Annotation) {
                let a = s.text(j).trim_start_matches('@');
                annotations.push(a.rsplit('.').next().unwrap_or(a).into());
                j += 1;
                if s.is(j, "(") {
                    j = s.skip_balanced(j);
                }
            } else if JAVA_MODIFIERS.contains(&s.text(j)) {
                modifiers.push(s.text(j).into());
                j += 1;
            } else {
                break;
            }
        }
        if matches!(s.text(j), "class" | "interface" | "enum") {
            i = j;
            start = true;
            continue;
        }
        if s.is(j, "<") {
            j = s.skip_balanced(j);
        }
        // a constructor: `Name(`
        if s.text(j) == class && s.is(j + 1, "(") {
            let params = java_params(&s, j + 1);
            let inject = annotations
                .iter()
                .find(|a| matches!(&***a, "Inject" | "AssistedInject"));
            if let Some(a) = inject
                && let Some(c) = out
                    .decls
                    .iter_mut()
                    .rfind(|d| d.kind.is_type() && d.name == class && d.offset < s.t[j].range.start)
            {
                c.annotations.push(a.clone());
                c.params = params;
            }
            i = j + 1;
            continue;
        }
        if !matches!(s.kind(j), Some(Tok::Ident | Tok::Keyword)) {
            i = j.max(i + 1);
            continue;
        }
        // the type: `a.b.C<D>[]` or `int...`
        let ty_start = j;
        j += 1;
        while s.is(j, ".") && s.kind(j + 1) == Some(Tok::Ident) {
            j += 2;
        }
        if s.is(j, "<") {
            j = s.skip_balanced(j);
        }
        while s.is(j, "[") && s.is(j + 1, "]") {
            j += 2;
        }
        // a Kotlin-only keyword (`value`, `data`, `open`…) is a plain name in Java
        if !matches!(s.kind(j), Some(Tok::Ident | Tok::Keyword)) {
            i = j.max(i + 1);
            continue;
        }
        let ty = s.join(ty_start, j);
        let name_at = j;
        let mut decl = Decl {
            name: s.text(j).to_string(),
            kind: Kind::Property,
            container: Some(class.as_str().into()),
            outer: outer(frames.iter().flatten().map(String::as_str)),
            offset: s.t[j].range.start,
            annotations,
            modifiers,
            params: Vec::new(),
            ty,
            mutable: false,
            body: None,
            supers: Vec::new(),
        };
        if s.is(j + 1, "(") {
            decl.kind = Kind::Fun;
            decl.params = java_params(&s, j + 1);
            let mut k = s.skip_balanced(j + 1);
            while k < s.t.len() && !s.is(k, "{") && !s.is(k, ";") {
                k += 1;
            }
            if s.is(k, "{") {
                let a = s.t[k].range.start;
                k = s.skip_balanced(k);
                decl.body = Some(a..s.t[k - 1].range.end);
            }
            found.push(decl);
            i = k;
            start = true;
            continue;
        }
        if !matches!(s.text(j + 1), "=" | ";" | ",") {
            i = name_at + 1;
            continue;
        }
        decl.mutable = !decl.has_modifier("final");
        // more declarators of the same type (`int a, b;`), up to the `;`
        let mut k = j + 1;
        let mut depth = 0;
        let mut extra = Vec::new();
        while k < s.t.len() {
            match s.text(k) {
                "(" | "{" | "[" => depth += 1,
                ")" | "}" | "]" => depth -= 1,
                ";" if depth == 0 => break,
                "," if depth == 0 && s.kind(k + 1) == Some(Tok::Ident) && !s.is(k + 2, "(") => {
                    extra.push(k + 1)
                }
                _ => {}
            }
            k += 1;
        }
        for e in extra {
            let mut d = decl.clone();
            d.name = s.text(e).to_string();
            d.offset = s.t[e].range.start;
            found.push(d);
        }
        found.push(decl);
        i = k;
    }
    out.decls.extend(found);
    out.decls.sort_by_key(|d| d.offset);
}

/// Parameters of a Java method whose `(` is at `open`: `final @A Type<X> name`.
fn java_params(s: &Scanner, open: usize) -> Vec<Param> {
    let end = s.skip_balanced(open);
    let mut out = Vec::new();
    let mut j = open + 1;
    while j + 1 < end {
        let mut k = j;
        let mut depth = 0;
        while k + 1 < end {
            match s.text(k) {
                "(" | "<" | "[" => depth += 1,
                ")" | ">" | "]" => depth -= 1,
                "," if depth == 0 => break,
                _ => {}
            }
            k += 1;
        }
        let mut a = j;
        while a < k && (s.kind(a) == Some(Tok::Annotation) || s.is(a, "final")) {
            a = if s.kind(a) == Some(Tok::Annotation) && s.is(a + 1, "(") {
                s.skip_balanced(a + 1)
            } else {
                a + 1
            };
        }
        let last = k.saturating_sub(1);
        // a Kotlin-only keyword (`value`, `data`, `open`…) is a plain name in Java
        if last > a && matches!(s.kind(last), Some(Tok::Ident | Tok::Keyword)) {
            let ty = s.join(a, last);
            out.push(Param {
                name: s.text(last).to_string(),
                vararg: ty.contains("..."),
                ty: ty.replace(" ...", "...").replace("...", "[]"),
                has_default: false,
                mutable: None,
                offset: s.t[last].range.start as u32,
            });
        }
        j = k + 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
package com.example.ui

import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier

data class User(val name: String, var age: Int)

object Repo { fun load(): List<User> = emptyList() }

interface Marker
@Composable fun AfterMarker() {}

interface Api { suspend fun get(id: Long): User
    fun set(value: String, data: Int) }

@Composable
fun UserCard(user: User, modifier: Modifier = Modifier, onClick: () -> Unit) {
    val x = remember { mutableStateOf(0) }
    fun local() {}
    Column(modifier) { Text(user.name) }
}

@Preview(name = "Card", showBackground = true)
@Composable
private fun UserCardPreview() { UserCard(User("a", 1), onClick = {}) }

class Vm @Inject constructor(private val api: Api) : ViewModel() {
    val state = MutableStateFlow(0)
    private var count: Int = 0
    enum class Kind { A, B }
    companion object { const val K = 1 }
    val Int.double get() = this * 2
}

fun <T> List<T>.second(): T = this[1]
typealias Users = List<User>
"#;

    fn find<'a>(f: &'a FileSyms, name: &str) -> &'a Decl {
        f.decls.iter().find(|d| d.name == name).unwrap_or_else(|| {
            panic!(
                "{name} missing: {:#?}",
                f.decls.iter().map(|d| &d.name).collect::<Vec<_>>()
            )
        })
    }

    #[test]
    fn a_function_type_does_not_hide_the_declarations_after_it() {
        let f = scan(
            "class A(v: Int) : Base<(Int) -> Unit>(), Named {\n    var onDone: ((Int) -> Unit)? = null\n    val rng: () -> Double\n    fun maker(): (String) -> Boolean = { true }\n    fun <T : (Int) -> Unit> last(): Int = 1\n}\n\nfun after() {}\n\nclass C<T : (Int) -> Unit>(val x: Int) : Named {\n    fun inC() {}\n}\n",
        );
        let found: Vec<_> = f.decls.iter().map(|d| (d.name.as_str(), d.ty.as_str())).collect();
        assert_eq!(
            found,
            [
                ("A", ""),
                ("onDone", "((Int) -> Unit)?"),
                ("rng", "() -> Double"),
                ("maker", "(String) -> Boolean"),
                ("last", "Int"),
                ("after", ""),
                ("x", "Int"), // (a constructor's properties come before their class)
                ("C", ""),
                ("inC", ""),
            ]
        );
        assert_eq!(f.decls[0].supers, ["Base", "Named"]);
        assert_eq!(f.decls[4].container.as_deref(), Some("A"));
        assert_eq!(find(&f, "C").supers, ["Named"]);
    }

    #[test]
    fn scans_package_imports_and_declarations() {
        let f = scan(SAMPLE);
        assert_eq!(f.package, "com.example.ui");
        assert_eq!(
            f.imports.iter().map(|s| &**s).collect::<Vec<_>>(),
            vec![
                "androidx.compose.runtime.Composable",
                "androidx.compose.ui.Modifier"
            ]
        );
        assert_eq!(find(&f, "User").kind, Kind::Class);
        assert_eq!(find(&f, "Repo").kind, Kind::Object);
        assert_eq!(find(&f, "load").container.as_deref(), Some("Repo"));
        assert_eq!(find(&f, "get").container.as_deref(), Some("Api"));
        assert_eq!(
            find(&f, "set")
                .params
                .iter()
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>(),
            vec!["value", "data"]
        );
        assert_eq!(find(&f, "Kind").kind, Kind::Enum);
        assert_eq!(find(&f, "A").container.as_deref(), Some("Kind"));
        assert_eq!(find(&f, "Companion").container.as_deref(), Some("Vm"));
        assert_eq!(find(&f, "K").container.as_deref(), Some("Companion"));
        assert_eq!(find(&f, "second").ty, "T");
        assert_eq!(find(&f, "Users").kind, Kind::TypeAlias);
        assert!(find(&f, "AfterMarker").is_composable());
        assert!(find(&f, "count").mutable);
        assert_eq!(find(&f, "count").ty, "Int");
        assert!(find(&f, "age").mutable);
        assert_eq!(find(&f, "double").container.as_deref(), Some("Vm"));
        assert!(
            !f.decls.iter().any(|d| d.name == "local" || d.name == "x"),
            "locals are not indexed"
        );
    }

    #[test]
    fn modifiers_after_an_annotation_with_spaced_arguments_are_kept() {
        let f = scan("package a\nclass M {\n    infix @Suppress (\"x\") fun merge(b: M) = this\n}\nprivate @Suppress (\"y\") val background = 1\n");
        assert!(find(&f, "merge").has_modifier("infix"));
        assert!(find(&f, "background").has_modifier("private"));
        let f = scan("package a\nprivate @get:kotlin.Deprecated (\"old\") val old: Int get() = 1\n");
        assert!(find(&f, "old").has_modifier("private"));
        let f = scan("package a\nprivate @get:com.data.Mark val marked get() = 1\n");
        assert!(find(&f, "marked").has_modifier("private"));
        let f = scan("package a\nprivate @field:[Volatile Transient] var grouped = 1\n");
        assert!(find(&f, "grouped").has_modifier("private"));
    }

    #[test]
    fn a_constructor_after_annotations_on_later_lines_is_read_and_a_class_without_one_as_before() {
        let f = scan("package a\nclass Vm\n@VisibleForTesting\n@Inject\ninternal constructor(\n    private val repo: Repo,\n) : ViewModel()\nclass W\n@Named(\"a\") @Inject\nconstructor(private val dep: Int)\n");
        for name in ["repo", "dep"] {
            assert!(find(&f, name).container.is_some(), "{name} is a constructor property");
            assert!(!find(&f, name).has_modifier("private"), "{name}");
        }
        let f = scan("package a\nclass Plain\n@Suppress(\"x\")\nprivate val top = 1\nclass Open\nprivate fun helper() = 1\n");
        assert!(find(&f, "top").container.is_none() && find(&f, "top").has_modifier("private"));
        assert!(find(&f, "helper").container.is_none() && find(&f, "helper").has_modifier("private"));
    }

    #[test]
    fn reads_preview_with_args_then_private_fun() {
        let f = scan(SAMPLE);
        let p = find(&f, "UserCardPreview");
        assert!(p.is_preview() && p.is_composable());
        assert_eq!(
            p.modifiers.iter().map(|s| &**s).collect::<Vec<_>>(),
            ["private"]
        );
        let card = find(&f, "UserCard");
        assert!(card.is_composable() && !card.is_preview());
        assert_eq!(card.params.len(), 3);
        assert_eq!(
            card.params[1],
            Param {
                name: "modifier".into(),
                ty: "Modifier".into(),
                has_default: true,
                mutable: None,
                vararg: false,
                offset: SAMPLE.find("modifier: Modifier").unwrap() as u32,
            }
        );
        assert_eq!(card.params[2].ty, "() -> Unit");
        let body = card.body.clone().unwrap();
        assert!(SAMPLE[body].contains("Column(modifier)"));
    }

    #[test]
    fn function_type_params_and_comparison_defaults() {
        let f = scan(
            "@Composable\nfun Screen(\n    state: UiState,\n    onEvent: (Event) -> Unit,\n    onBack: () -> Unit,\n    map: Map<String, (Int) -> Unit>,\n    big: Boolean = a < b,\n    onDone: () -> Unit = {},\n) {}\n",
        );
        let s = find(&f, "Screen");
        assert_eq!(
            s.params
                .iter()
                .map(|p| (p.name.as_str(), p.ty.as_str()))
                .collect::<Vec<_>>(),
            [
                ("state", "UiState"),
                ("onEvent", "(Event) -> Unit"),
                ("onBack", "() -> Unit"),
                ("map", "Map<String, (Int) -> Unit>"),
                ("big", "Boolean"),
                ("onDone", "() -> Unit"),
            ]
        );
        assert!(s.params[5].has_default);
    }

    #[test]
    fn constructor_params_and_injected_constructor() {
        let f = scan(SAMPLE);
        let vm = find(&f, "Vm");
        assert_eq!(vm.params[0].name, "api");
        assert!(vm.has_annotation("Inject"), "{:?}", vm.annotations);
        assert_eq!(find(&f, "state").container.as_deref(), Some("Vm"));
    }

    #[test]
    fn supertypes_of_kotlin_and_java_classes() {
        let f = scan(
            "class A(val x: Int) : Base(x), com.demo.Api, Listener<Int> by impl {\n}\ninterface I : J, K\nobject O : Runnable { override fun run() {} }\nclass Plain\n",
        );
        let supers = |n: &str| find(&f, n).supers.clone();
        assert_eq!(supers("A"), vec!["Base", "Api", "Listener"]);
        assert_eq!(supers("I"), vec!["J", "K"]);
        assert_eq!(supers("O"), vec!["Runnable"]);
        assert!(supers("Plain").is_empty());
        let j = scan("public class Foo extends Bar implements Baz, java.io.Closeable {\n}\n");
        assert_eq!(find(&j, "Foo").supers, vec!["Bar", "Baz", "Closeable"]);
    }

    #[test]
    fn java_members_named_like_kotlin_keywords_are_kept() {
        let syms = scan_file(
            std::path::Path::new("R.java"),
            "package a;\n\nclass R {\n    public int value(int value) { return value; }\n    String data;\n}\n",
        );
        let names: Vec<&str> = syms.decls.iter().map(|d| d.name.as_str()).collect();
        assert!(
            names.contains(&"value") && names.contains(&"data"),
            "{names:?}"
        );
    }

    #[test]
    fn java_classes_are_found() {
        let f = scan(
            "package a.b;\nimport x.Y;\npublic final class Foo extends Bar implements Baz {\n  void run() {}\n  static class Inner {}\n}\n",
        );
        assert_eq!(f.package, "a.b");
        assert_eq!(find(&f, "Foo").kind, Kind::Class);
        assert_eq!(find(&f, "Inner").container.as_deref(), Some("Foo"));
    }

    #[test]
    fn declarations_know_every_class_around_them() {
        let src = "class Zed { class Inner }\nclass A(val v: Int) {\n    class Inner { class A }\n";
        let f = scan(&format!("{src}    class Widget {{ fun go() {{}} }}\n}}\n"));
        let at = |name: &str, n: usize| f.decls.iter().filter(|d| d.name == name).nth(n).unwrap();
        assert_eq!(at("Widget", 0).outer.as_deref(), Some("A"));
        assert_eq!(at("go", 0).outer.as_deref(), Some("A.Widget"));
        assert_eq!(at("A", 1).outer.as_deref(), Some("A.Inner"));
        assert_eq!(at("Inner", 0).outer.as_deref(), Some("Zed"));
        assert_eq!(at("v", 0).outer.as_deref(), Some("A"));
        assert_eq!(at("Zed", 0).outer, None);
        // a constructor property, a property, a type alias and an enum entry two classes in
        let src = "class B {\n  class Y(val w: Int) {\n    val p = 1\n    typealias T = Int\n    enum class E { ONE }\n  }\n}\n";
        let f = scan(src);
        let at = |name: &str| f.decls.iter().find(|d| d.name == name).unwrap().outer.clone();
        assert_eq!(at("w").as_deref(), Some("B.Y"));
        assert_eq!(at("p").as_deref(), Some("B.Y"));
        assert_eq!(at("T").as_deref(), Some("B.Y"));
        assert_eq!(at("ONE").as_deref(), Some("B.Y.E"));
        // a Java member
        let src = "class R {\n  static class S {\n    int n;\n  }\n}\n";
        let j = scan_file(std::path::Path::new("R.java"), src);
        let n = j.decls.iter().find(|d| d.name == "n").unwrap();
        assert_eq!(n.outer.as_deref(), Some("R.S"));
    }

    #[test]
    fn a_named_object_after_a_property_initializer_is_a_declaration_like_kotlinc() {
        let f = scan(
            "val limit = 1\nobject Dimens {\n    val x = 1\n}\nval r =\n    object : Runnable { override fun run() {} }\nfun g() = 1\n",
        );
        let names: Vec<_> = f.decls.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, vec!["limit", "Dimens", "x", "r", "g"]);
        assert_eq!(find(&f, "x").container.as_deref(), Some("Dimens"));
    }

    #[test]
    fn class_literals_and_object_expressions_are_not_declarations() {
        let f = scan(
            "val k = Foo::class.java\nval l = object : Runnable { override fun run() {} }\nfun g() = 1\n",
        );
        let names: Vec<_> = f.decls.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, vec!["k", "l", "g"]);
    }

    #[test]
    fn names_in_enum_entry_arguments_are_not_entries() {
        let f = scan(
            "package a\nenum class Service(val id: String, val stops: List<Int>, val kmh: Int) {\n    \
             Fast(\"f\", listOf(0, 11, 15), 130),\n    \
             Slow(\"s\", listOf(near, far), kmh = 60) { override fun x() = 1 },\n    \
             Local(\"l\", emptyList(), 40);\n    constructor(id: String, a: Int) : this(id, listOf(a), 1)\n    \
             fun label() = id\n}\nclass After\n",
        );
        let entries: Vec<_> = f
            .decls
            .iter()
            .filter(|d| d.container.as_deref() == Some("Service") && d.kind == Kind::Property)
            .map(|d| d.name.as_str())
            .collect();
        assert_eq!(entries, vec!["id", "stops", "kmh", "Fast", "Slow", "Local"], "constructor properties and the entries only");
        let has = |f: &FileSyms, name: &str, kind: Kind, container: Option<&str>| {
            f.decls.iter().any(|d| d.name.as_str() == name && d.kind == kind && d.container.as_deref() == container)
        };
        assert!(has(&f, "label", Kind::Fun, Some("Service")), "a member after the entries");
        assert!(has(&f, "After", Kind::Class, None), "a class after the enum");
        // while typing, an unclosed `(` must not hide what follows
        let f = scan("package a\nenum class E(val n: Int) {\n    A(1, B(2);\n    fun label() = \"x\"\n}\nclass After\n");
        assert!(has(&f, "label", Kind::Fun, Some("E")), "a member after an unclosed `(`");
        assert!(has(&f, "After", Kind::Class, None), "a class after an unclosed `(`");
        // a stray `)` inside an open `{` is no end of the arguments
        let f = scan("package a\nenum class E(val n: Int) {\n    A(run { ) 1 }), B(2);\n    fun label() = n\n}\n");
        assert!(has(&f, "B", Kind::Property, Some("E")), "an entry after a stray `)` in a lambda");
        assert!(has(&f, "label", Kind::Fun, Some("E")), "a member after a stray `)` in a lambda");
        // a `)` typed far below an unclosed `(` takes nothing back
        let f = scan("package a\nenum class E(val n: Int) {\n    A(1, B(2);\n    fun label() {}\n    )\n}\nclass After\n");
        assert!(has(&f, "B", Kind::Property, Some("E")), "an entry before a `;` and a stray `)`");
        assert!(has(&f, "label", Kind::Fun, Some("E")), "a member before a stray `)`");
        assert!(has(&f, "After", Kind::Class, None), "a class after a stray `)`");
        // a `)` after a `;` on the same line takes nothing back
        let f = scan("package a\nenum class E(val n: Int) { A(1, B(2); ) }\n");
        assert!(has(&f, "B", Kind::Property, Some("E")), "an entry before a `;` and a stray `)`");
        // a `)` lines below an unclosed `(` takes nothing back
        let f = scan("package a\nenum class E(val n: Int) {\n    A(1,\n    B(2), C(3)\n    )\n}\n");
        assert!(has(&f, "B", Kind::Property, Some("E")) && has(&f, "C", Kind::Property, Some("E")), "entries above a `)` lines below");
        // the entries of a body closed inside the `( )` stay; the outer ones made around it go
        let f = scan("package a\nenum class E { A(q, B, enum class Inner { X, Y }, C) }\n");
        assert!(has(&f, "X", Kind::Property, Some("Inner")) && has(&f, "Y", Kind::Property, Some("Inner")), "an inner enum's entries");
        assert!(has(&f, "Inner", Kind::Enum, Some("E")), "the inner enum");
        assert!(!has(&f, "B", Kind::Property, Some("E")) && !has(&f, "C", Kind::Property, Some("E")), "arguments around it");
        // a `)` in an inner body is not the outer `(`'s
        let f = scan("package a\nenum class E { A(enum class I { X, Y ) }) }\n");
        assert!(has(&f, "X", Kind::Property, Some("I")) && has(&f, "Y", Kind::Property, Some("I")), "entries before a `)` of an inner body");
        // a mark of a closed body is not the next body's
        let f = scan("package a\nenum class E { A(1 } enum class F { B, C) }\n");
        assert!(has(&f, "B", Kind::Property, Some("F")) && has(&f, "C", Kind::Property, Some("F")), "entries of the next enum");
    }
}
