//! A minimal JVM class-file reader: the class name, its kind, and its public static methods with
//! whether they carry `@Composable`. Enough to index library classes and Kotlin top-level functions
//! (`TextKt.Text`) from jars and aars that ship without sources.

pub struct ClassInfo {
    /// Internal name, e.g. `androidx/compose/material3/TextKt`.
    pub name: String,
    pub public: bool,
    pub kind: ClassKind,
    /// Public static methods: (name, is @Composable).
    pub statics: Vec<(String, bool)>,
    /// Constructors and methods: (name, descriptor, access flags).
    pub methods: Vec<(String, String, u16)>,
    /// Kotlin binaries can hide member extensions behind ordinary JVM methods.
    pub kotlin: bool,
    /// Kotlin extension names, when the package metadata could be read.
    pub extension_names: Option<Vec<String>>,
    /// A class whose JVM signatures can expose raw types.
    pub generic: bool,
    /// Methods whose return type is nullable or not fully described by the JVM descriptor.
    pub uncertain_returns: Vec<(String, String)>,
    /// Fields by name and access flags.
    pub fields: Vec<(String, u16)>,
    /// The superclass and interfaces, dotted (`android.content.ContextWrapper`; a nested class
    /// `Outer.Inner`); no `java.lang.Object`.
    pub supers: Vec<String>,
}

impl ClassInfo {
    pub fn stub_methods(&self) -> impl Iterator<Item = &(String, String, u16)> {
        self.methods.iter().filter(|(n, _, flags)| flags & 0x1002 == 0 && n != "<clinit>" && !n.contains('$'))
    }

    pub fn competing_methods(&self) -> (bool, Vec<String>) {
        if let Some(names) = &self.extension_names {
            return (false, names.clone());
        }
        (true, self.methods.iter().filter(|(_, _, flags)| flags & 9 == 9)
            .filter_map(|(_, desc, _)| object_type(desc.strip_prefix('(')?.split_once(';')?.0))
            .collect())
    }
}

/// An object descriptor without its trailing semicolon.
pub fn object_type(desc: &str) -> Option<String> {
    Some(desc.strip_prefix('L')?.replace(['/', '$'], "."))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClassKind {
    Class,
    Interface,
    Enum,
    Annotation,
}

struct R<'a> {
    b: &'a [u8],
    at: usize,
    /// How deep [`element_value`] is: a bad class file could nest values until the stack ends.
    depth: u32,
}

impl R<'_> {
    fn u1(&mut self) -> Option<u8> {
        let v = *self.b.get(self.at)?;
        self.at += 1;
        Some(v)
    }
    fn u2(&mut self) -> Option<u16> {
        Some(u16::from(self.u1()?) << 8 | u16::from(self.u1()?))
    }
    fn u4(&mut self) -> Option<u32> {
        Some(u32::from(self.u2()?) << 16 | u32::from(self.u2()?))
    }
    fn skip(&mut self, n: usize) -> Option<()> {
        (self.at + n <= self.b.len()).then(|| self.at += n)
    }
}

const COMPOSABLE: &str = "Landroidx/compose/runtime/Composable;";

pub fn parse(bytes: &[u8]) -> Option<ClassInfo> {
    read(bytes, false)
}

pub fn parse_chain(bytes: &[u8]) -> Option<ClassInfo> {
    read(bytes, true)
}

fn read(bytes: &[u8], chain: bool) -> Option<ClassInfo> {
    let mut r = R { b: bytes, at: 0, depth: 0 };
    if r.u4()? != 0xCAFE_BABE {
        return None;
    }
    r.skip(4)?;
    let count = r.u2()? as usize;
    let mut utf8 = vec![None; count];
    let mut class_name_idx: Vec<u16> = vec![0; count];
    let mut integers = vec![None; count];
    let mut i = 1;
    while i < count {
        match r.u1()? {
            1 => {
                let n = r.u2()? as usize;
                let s = bytes.get(r.at..r.at + n)?;
                utf8[i] = Some(s);
                r.skip(n)?;
            }
            7 => class_name_idx[i] = r.u2()?,
            8 | 16 | 19 | 20 => {
                r.skip(2)?;
            }
            3 => integers[i] = Some(r.u4()?),
            4 | 9 | 10 | 11 | 12 | 17 | 18 => {
                r.skip(4)?;
            }
            5 | 6 => {
                r.skip(8)?;
                i += 1; // longs and doubles take two slots
            }
            15 => {
                r.skip(3)?;
            }
            _ => return None,
        }
        i += 1;
    }
    let raw = |idx: u16| utf8.get(idx as usize).copied().flatten();
    let text = |idx| raw(idx).map(|s| String::from_utf8_lossy(s).into_owned());
    let access = r.u2()?;
    let this = r.u2()?;
    let name = text(*class_name_idx.get(this as usize)?)?;
    let dotted = |idx: u16| {
        class_name_idx
            .get(idx as usize)
            .and_then(|&n| text(n))
            .map(|s| s.replace(['/', '$'], "."))
            .filter(|s| s != "java.lang.Object")
    };
    let mut supers: Vec<String> = dotted(r.u2()?).into_iter().collect();
    for _ in 0..r.u2()? {
        supers.extend(dotted(r.u2()?));
    }
    let mut field_names = Vec::new();
    for _ in 0..r.u2()? {
        let f_access = r.u2()?;
        let f_name = text(r.u2()?).unwrap_or_default();
        r.skip(2)?;
        skip_attributes(&mut r)?;
        if chain || f_access & 0x1000 == 0 && f_access & 5 != 0 {
            field_names.push((f_name, f_access));
        }
    }
    let mut statics = Vec::new();
    let mut methods = Vec::new();
    let mut uncertain_returns = Vec::new();
    for _ in 0..r.u2()? {
        let m_access = r.u2()?;
        let m_name = text(r.u2()?).unwrap_or_default();
        let m_desc = text(r.u2()?).unwrap_or_default();
        let mut composable = false;
        let mut uncertain_return = false;
        for _ in 0..r.u2()? {
            let a_name = text(r.u2()?).unwrap_or_default();
            let len = r.u4()? as usize;
            let end = r.at + len;
            // The ordinary index still uses the original attribute filter.
            let declaration_annotations = if chain {
                annotations(&a_name)
            } else {
                a_name.ends_with("Annotations") && !a_name.contains("Parameter")
            };
            if declaration_annotations {
                let mut a = R {
                    b: bytes.get(..end)?,
                    at: r.at,
                    depth: 0,
                };
                for _ in 0..a.u2()? {
                    let ty = annotation(&mut a, &text)?;
                    composable |= ty == COMPOSABLE;
                    uncertain_return |= ty.ends_with("/Nullable;");
                }
            }
            if chain && a_name == "Signature" && len == 2 {
                uncertain_return |= text(r.u2()?).is_none_or(|sig| {
                    sig.rsplit_once(')').is_none_or(|(_, ret)| ret.starts_with('T') || ret.contains('<'))
                });
            }
            r.at = end;
        }
        if uncertain_return {
            uncertain_returns.push((m_name.clone(), m_desc.clone()));
        }
        if chain || m_access & 0x1000 == 0 && m_access & 5 != 0
            && m_name != "<clinit>" && !m_name.contains('$')
        {
            methods.push((m_name.clone(), m_desc, m_access));
        }
        // public (0x1) static (0x8), not synthetic (0x1000)
        if m_access & 0x1009 == 0x0009 && !m_name.starts_with('<') && !m_name.contains('$') {
            statics.push((m_name, composable));
        }
    }
    let mut generic = false;
    let mut extension_names = None;
    let _ = chain.then(|| -> Option<()> {
        for _ in 0..r.u2()? {
            let attribute = text(r.u2()?)?;
            let len = r.u4()? as usize;
            let end = r.at + len;
            if attribute == "Signature" && len == 2 {
                generic = text(r.u2()?).is_some_and(|s| s.starts_with('<'));
            } else if annotations(&attribute) {
                let mut a = R { b: bytes.get(..end)?, at: r.at, depth: 0 };
                for _ in 0..a.u2()? {
                    if raw(a.u2()?)? == b"Lkotlin/Metadata;" {
                        extension_names = extension_metadata(&mut a, &raw, &integers);
                        break;
                    }
                    for _ in 0..a.u2()? {
                        a.skip(2)?;
                        element_value(&mut a, &text)?;
                    }
                }
            }
            r.skip(end - r.at)?;
        }
        Some(())
    });
    let kind = if access & 0x2000 != 0 {
        ClassKind::Annotation
    } else if access & 0x0200 != 0 {
        ClassKind::Interface
    } else if access & 0x4000 != 0 {
        ClassKind::Enum
    } else {
        ClassKind::Class
    };
    Some(ClassInfo {
        name,
        public: access & 0x0001 != 0 && access & 0x1000 == 0,
        kind,
        statics,
        methods,
        kotlin: utf8.iter().flatten().any(|s| *s == b"Lkotlin/Metadata;"),
        extension_names,
        generic,
        uncertain_returns,
        fields: field_names,
        supers,
    })
}

fn skip_attributes(r: &mut R) -> Option<()> {
    for _ in 0..r.u2()? {
        r.skip(2)?;
        let len = r.u4()? as usize;
        r.skip(len)?;
    }
    Some(())
}

fn annotations(attribute: &str) -> bool {
    matches!(attribute, "RuntimeVisibleAnnotations" | "RuntimeInvisibleAnnotations")
}

fn annotation(r: &mut R, text: &dyn Fn(u16) -> Option<String>) -> Option<String> {
    let ty = text(r.u2()?).unwrap_or_default();
    for _ in 0..r.u2()? {
        r.skip(2)?;
        element_value(r, text)?;
    }
    Some(ty)
}

fn extension_metadata<'a>(
    r: &mut R, raw: &dyn Fn(u16) -> Option<&'a [u8]>, integers: &[Option<u32>],
) -> Option<Vec<String>> {
    let (mut kind, mut data, mut strings) = (1, Vec::new(), Vec::new());
    for _ in 0..r.u2()? {
        match raw(r.u2()?)? {
            b"k" => {
                if r.u1()? != b'I' { return None }
                kind = integers.get(r.u2()? as usize).copied().flatten()?;
            }
            key @ (b"d1" | b"d2") => {
                if r.u1()? != b'[' { return None }
                let dest = if key == b"d1" { &mut data } else { &mut strings };
                for _ in 0..r.u2()? {
                    if r.u1()? != b's' { return None }
                    dest.push(raw(r.u2()?)?);
                }
            }
            _ => element_value(r, &|_| None)?,
        }
    }
    match kind {
        1 | 3 | 4 => return Some(Vec::new()), // Classes, synthetic classes and multifile facades.
        2 | 5 => {}
        _ => return None,
    }
    // Modern Kotlin stores bytes as characters, prefixed by a NUL in modified UTF-8.
    let (first, tail) = data.split_first()?;
    let mut bytes = Vec::new();
    for mut chunk in std::iter::once(first.strip_prefix(&[0xc0, 0x80])?).chain(tail.iter().copied()) {
        while let Some((&byte, rest)) = chunk.split_first() {
            chunk = rest;
            if byte < 128 {
                bytes.push(byte);
            } else {
                let (&low, rest) = chunk.split_first()?;
                if !matches!(byte, 0xc0 | 0xc2 | 0xc3) || low & 0xc0 != 0x80 { return None }
                bytes.push((byte & 3) << 6 | low & 63);
                chunk = rest;
            }
        }
    }
    let mut package = bytes.as_slice();
    let table = proto_bytes(&mut package)?;
    // Function and property names normally use literal string-table slots. A transformed name
    // leaves the facade on the descriptor-based fallback path.
    let mut plain = Vec::new();
    for (_, _, record) in proto_fields(table)?.into_iter().filter(|(n, _, _)| *n == 1) {
        let fields = proto_fields(record)?;
        let count = fields.iter().find(|(n, _, _)| *n == 1).map_or(1, |f| f.1);
        if count > strings.len().checked_sub(plain.len())? { return None }
        plain.resize(plain.len() + count, fields.iter().all(|(n, _, _)| *n == 1));
    }
    let mut names = Vec::new();
    for (field, _, declaration) in proto_fields(package)? {
        let receiver_id = match field { 3 => 8, 4 => 10, _ => continue };
        let fields = proto_fields(declaration)?;
        if fields.iter().any(|(n, _, _)| *n == 5 || *n == receiver_id) {
            let index = fields.iter().find(|(n, _, _)| *n == 2)?.1;
            if !*plain.get(index)? { return None }
            names.push(std::str::from_utf8(strings.get(index)?).ok()?.to_string());
        }
    }
    Some(names)
}

fn proto_int(bytes: &mut &[u8]) -> Option<usize> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let (&byte, rest) = bytes.split_first()?;
        *bytes = rest;
        value |= u64::from(byte & 127) << shift;
        if byte < 128 { return usize::try_from(value).ok() }
    }
    None
}

fn proto_bytes<'a>(bytes: &mut &'a [u8]) -> Option<&'a [u8]> {
    let len = proto_int(bytes)?;
    let (field, rest) = bytes.split_at_checked(len)?;
    *bytes = rest;
    Some(field)
}

fn proto_fields(mut bytes: &[u8]) -> Option<Vec<(usize, usize, &[u8])>> {
    let mut fields = Vec::new();
    while !bytes.is_empty() {
        let tag = proto_int(&mut bytes)?;
        let (value, data) = match tag & 7 {
            0 => (proto_int(&mut bytes)?, &[][..]),
            2 => (0, proto_bytes(&mut bytes)?),
            _ => return None,
        };
        fields.push((tag >> 3, value, data));
    }
    Some(fields)
}

fn element_value(r: &mut R, text: &dyn Fn(u16) -> Option<String>) -> Option<()> {
    r.depth += 1;
    if r.depth > 64 {
        return None;
    }
    let v = match r.u1()? {
        b'B' | b'C' | b'D' | b'F' | b'I' | b'J' | b'S' | b'Z' | b's' | b'c' => r.skip(2),
        b'e' => r.skip(4),
        b'@' => annotation(r, text).map(|_| ()),
        b'[' => {
            for _ in 0..r.u2()? {
                element_value(r, text)?;
            }
            Some(())
        }
        _ => None,
    };
    r.depth -= 1;
    v
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    #[test]
    fn deeply_nested_annotation_values_stop_without_overflow() {
        // `[`, one element, 100,000 times: no stack overflow, no value
        let b: Vec<u8> = [b'[', 0, 1].repeat(100_000);
        let mut r = R { b: &b, at: 0, depth: 0 };
        assert_eq!(element_value(&mut r, &|_| None), None);
        // 64 levels still read
        let mut b = [b'[', 0, 1].repeat(63);
        b.extend([b'Z', 0, 0]);
        let mut r = R { b: &b, at: 0, depth: 0 };
        assert_eq!(element_value(&mut r, &|_| None), Some(()));
    }

    /// Compiles Java sources with javac into `dir`; returns the class files, or None without a JDK.
    pub fn javac(dir: &Path, sources: &[(&str, &str)]) -> Option<Vec<(String, Vec<u8>)>> {
        let src = dir.join("src");
        let out = dir.join("classes");
        let mut files: Vec<PathBuf> = Vec::new();
        for (rel, code) in sources {
            let p = src.join(rel);
            std::fs::create_dir_all(p.parent()?).ok()?;
            std::fs::write(&p, code).ok()?;
            files.push(p);
        }
        let ok = std::process::Command::new("javac")
            .arg("-d")
            .arg(&out)
            .args(&files)
            .status()
            .ok()?
            .success();
        if !ok {
            return None;
        }
        let mut v = Vec::new();
        for e in ignore::WalkBuilder::new(&out)
            .build()
            .filter_map(Result::ok)
            .filter(|e| e.path().extension().is_some_and(|x| x == "class"))
        {
            v.push((
                e.path()
                    .strip_prefix(&out)
                    .ok()?
                    .to_string_lossy()
                    .into_owned(),
                std::fs::read(e.path()).ok()?,
            ));
        }
        Some(v)
    }

    pub const COMPOSABLE_SRC: (&str, &str) = (
        "androidx/compose/runtime/Composable.java",
        "package androidx.compose.runtime;\nimport java.lang.annotation.*;\n@Retention(RetentionPolicy.CLASS)\npublic @interface Composable {}\n",
    );
    pub const TEXT_SRC: (&str, &str) = ("demo/ui/TextKt.java", "package demo.ui;\npublic final class TextKt {\n  @androidx.compose.runtime.Composable @Deprecated public static void Text(String s) {}
  @androidx.compose.runtime.Composable public static void Text(int resId) {}\n  public static int helper(long a, double b) { return 1; }\n  private static void hidden() {}\n}\n");

    #[test]
    fn reads_names_kinds_and_composable_statics() {
        let dir = std::env::temp_dir().join(format!("droid-lite-classfile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let Some(classes) = javac(
            &dir,
            &[
                COMPOSABLE_SRC,
                TEXT_SRC,
                (
                    "demo/ui/Mode.java",
                    "package demo.ui; public enum Mode { A, B; public static final long BIG = 1L << 40; }",
                ),
            ],
        ) else {
            eprintln!("no javac: skipped");
            return;
        };
        let get =
            |n: &str| parse(&classes.iter().find(|(p, _)| p.ends_with(n)).unwrap().1).unwrap();
        let text = get("TextKt.class");
        assert_eq!(text.name, "demo/ui/TextKt");
        assert!(text.public);
        assert_eq!(
            text.statics,
            vec![
                ("Text".to_string(), true),
                ("Text".to_string(), true),
                ("helper".to_string(), false)
            ]
        );
        assert_eq!(get("Composable.class").kind, ClassKind::Annotation);
        assert_eq!(get("Mode.class").kind, ClassKind::Enum);
        assert!(parse(b"not a class").is_none());
        std::fs::remove_dir_all(&dir).ok();
    }
}
