//! How Kotlin and Java see each other's properties: a Java `getFoo()` / `setFoo(x)` pair is the
//! Kotlin property `foo`, and a Kotlin property `foo` is `getFoo()` / `setFoo(x)` in Java. Only the
//! name rules live here; which declarations they apply to is decided by the resolver.

/// How a use touches a property: Kotlin's `x.foo = v` writes it (the Java setter), `x.foo += 1`
/// and `x.foo++` do both, `Type::foo` (a property reference) may do both, anything else reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Read,
    Write,
    Both,
    /// A `[name]` link in a KDoc comment: no read or write, Find usages lists it on its own.
    Doc,
}

impl Access {
    /// Whether a use of this kind calls an accessor of `role`.
    pub fn calls(self, role: Role) -> bool {
        match self {
            Access::Both => true,
            Access::Write => role == Role::Set,
            Access::Read => role != Role::Set,
            Access::Doc => false,
        }
    }
}

/// What a Java method is to Kotlin, by its name alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// `getFoo()`: the property `foo`.
    Get,
    /// `isFoo()` returning a boolean: the property `isFoo`.
    Is,
    /// `setFoo(x)`: writes the property `foo` (or `isFoo` when that getter exists).
    Set,
}

/// The role of a Java method named `name` and the property name it gives (for [`Role::Set`],
/// the plain one: `setFoo` gives `foo`; `isFoo` is tried by the caller too). A prefix followed by
/// a lower-case letter or nothing (`getfoo`, `get`) is no accessor.
pub fn java_role(name: &str) -> Option<(Role, String)> {
    for (prefix, role) in [("get", Role::Get), ("is", Role::Is), ("set", Role::Set)] {
        let Some(rest) = name.strip_prefix(prefix) else {
            continue;
        };
        // kotlinc rules out only nothing or a lower-case ASCII letter after the prefix
        // (`propertyNameFromAccessorMethodName`): `get_x` is `_x`, `get2D` is `2D`
        if rest.is_empty() || rest.starts_with(|c: char| c.is_ascii_lowercase()) {
            continue;
        }
        let prop = if role == Role::Is {
            name.to_string()
        } else {
            decapitalize(rest)
        };
        return Some((role, prop));
    }
    None
}

/// Kotlin's rule for the property name of a getter's tail: `Foo` is `foo`, `URL` is `url`,
/// `URLString` is `urlString` (a run of capitals is lowered up to the last one before a
/// lower-case letter).
pub fn decapitalize(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let upper = |i: usize| chars.get(i).is_some_and(|c| c.is_ascii_uppercase());
    if !upper(0) {
        return s.to_string();
    }
    if !upper(1) {
        return chars[0].to_ascii_lowercase().to_string() + &s[chars[0].len_utf8()..];
    }
    // the run of capitals; the last of it starts the next word when a lower-case letter follows
    let run = chars.iter().take_while(|c| c.is_ascii_uppercase()).count();
    let lower = if run == chars.len() { run } else { run - 1 };
    chars
        .iter()
        .enumerate()
        .map(|(i, c)| {
            if i < lower {
                c.to_ascii_lowercase()
            } else {
                *c
            }
        })
        .collect()
}

/// `foo` to `Foo` (ASCII only, like the Kotlin compiler).
pub fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_ascii_uppercase().to_string() + c.as_str(),
        None => String::new(),
    }
}

/// Whether a Kotlin property name has the `is` form: `isOn` (getter `isOn()`, setter `setOn()`).
pub fn is_form(prop: &str) -> bool {
    prop.strip_prefix("is")
        .is_some_and(|r| r.starts_with(|c: char| !c.is_ascii_lowercase()))
}

/// The Java names of a Kotlin property's getter and setter when no `@JvmName` changes them.
pub fn default_accessors(prop: &str) -> (String, String) {
    if is_form(prop) {
        (prop.to_string(), format!("set{}", &prop[2..]))
    } else {
        (
            format!("get{}", capitalize(prop)),
            format!("set{}", capitalize(prop)),
        )
    }
}

#[cfg(test)]
thread_local! {
    /// Candidate spellings [`java_names_of`] built (tests bound them, not the time they take).
    pub static ACRONYM_CANDIDATES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The longest word [`java_names_of`] spells acronyms for (a longer one gets its plain names).
const MAX_WORD: usize = 128;
/// The most leading capitals of an acronym it tries.
const MAX_ACRONYM: usize = 16;

/// Every Java method name that is the getter or setter of the Kotlin property `prop`: the names
/// whose property name ([`java_role`]) is `prop`, so `url` is `getUrl` and `getURL`, `urlString`
/// is `getUrlString` and `getURLString`; for an `is` property, `isOn` and `setOn`.
pub fn java_names_of(prop: &str) -> Vec<String> {
    if prop.len() > MAX_WORD {
        let c = capitalize(prop);
        return vec![format!("get{c}"), format!("set{c}")];
    }
    let chars: Vec<char> = prop.chars().collect();
    // an acronym starts the name: only its first letters can be in capitals
    let longest = chars.len().min(MAX_ACRONYM);
    let mut tails: Vec<String> = Vec::new();
    for k in 1..=longest {
        #[cfg(test)]
        ACRONYM_CANDIDATES.with(|n| n.set(n.get() + 1));
        let t: String = chars[..k]
            .iter()
            .map(char::to_ascii_uppercase)
            .chain(chars[k..].iter().copied())
            .collect();
        if decapitalize(&t) == prop && !tails.contains(&t) {
            tails.push(t);
        }
    }
    let mut v: Vec<String> = tails
        .iter()
        .flat_map(|t| [format!("get{t}"), format!("set{t}")])
        .collect();
    if is_form(prop) {
        v.extend([prop.to_string(), format!("set{}", &prop[2..])]);
    }
    v
}

/// The other language's spellings of a declaration named `name`: the property a Java `getFoo` /
/// `setFoo` / `isFoo` is (`foo`, and `isFoo` for a setter), or the accessor names a Kotlin
/// property `foo` has (`getFoo`, `setFoo`). A `@JvmName` rename is not covered.
pub fn property_spellings(name: &str) -> Vec<String> {
    match java_role(name) {
        Some((Role::Set, prop)) => vec![prop, format!("is{}", &name[3..])],
        Some((_, prop)) => vec![prop],
        None => java_names_of(name),
    }
}

/// Whether a Java return type is a boolean (an `isFoo()` getter needs one).
pub fn is_boolean(ty: &str) -> bool {
    matches!(ty.trim(), "boolean" | "Boolean" | "java.lang.Boolean")
}

/// A Java type as text without generics, annotations or a package: what two accessors compare.
pub fn plain_type(ty: &str) -> String {
    let t = ty.split('<').next().unwrap_or(ty);
    let t = t.split_whitespace().last().unwrap_or(t);
    t.rsplit('.').next().unwrap_or(t).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_getter_name_gives_the_property_name_like_kotlinc() {
        assert_eq!(java_role("getFoo"), Some((Role::Get, "foo".into())));
        assert_eq!(java_role("getURL"), Some((Role::Get, "url".into())));
        assert_eq!(
            java_role("getURLString"),
            Some((Role::Get, "urlString".into()))
        );
        assert_eq!(java_role("getX"), Some((Role::Get, "x".into())));
        assert_eq!(java_role("isOn"), Some((Role::Is, "isOn".into())));
        assert_eq!(java_role("setOn"), Some((Role::Set, "on".into())));
        assert_eq!(java_role("setURL"), Some((Role::Set, "url".into())));
    }

    #[test]
    fn the_java_names_of_a_property_are_every_spelling_its_property_name_comes_from() {
        let names = |p: &str| {
            let mut v = java_names_of(p);
            v.sort();
            v
        };
        assert_eq!(names("url"), ["getURL", "getUrl", "setURL", "setUrl"]);
        assert_eq!(
            names("urlString"),
            ["getURLString", "getUrlString", "setURLString", "setUrlString"]
        );
        assert_eq!(names("foo"), ["getFOO", "getFoo", "setFOO", "setFoo"]);
        assert_eq!(
            names("isOn"),
            ["getISOn", "getIsOn", "isOn", "setISOn", "setIsOn", "setOn"]
        );
        for p in ["url", "urlString", "x", "_x", "a1"] {
            for n in java_names_of(p) {
                assert_eq!(java_role(&n).map(|(_, prop)| prop).as_deref(), Some(p), "{n}");
            }
        }
    }

    #[test]
    fn the_java_names_of_a_very_long_word_build_no_acronym_candidate_and_a_real_one_matches() {
        ACRONYM_CANDIDATES.with(|n| n.set(0));
        let long = "a".repeat(64 * 1024);
        let names = java_names_of(&long);
        assert_eq!(names.len(), 2, "the plain getter and setter");
        assert_eq!(ACRONYM_CANDIDATES.with(|n| n.get()), 0, "no candidate was built");
        let urls = java_names_of("urlString");
        assert!(urls.contains(&"getURLString".to_string()));
        assert!(ACRONYM_CANDIDATES.with(|n| n.get()) <= MAX_ACRONYM);
    }

    #[test]
    fn only_a_lowercase_letter_after_the_prefix_rules_an_accessor_out_like_kotlinc() {
        // kotlinc's propertyNameFromAccessorMethodName: `identifier[prefix.length] in 'a'..'z'`
        assert_eq!(java_role("get_x"), Some((Role::Get, "_x".into())));
        assert_eq!(java_role("get2D"), Some((Role::Get, "2D".into())));
        assert_eq!(java_role("set_x"), Some((Role::Set, "_x".into())));
        assert_eq!(java_role("getfoo"), None);
    }

    #[test]
    fn a_prefix_without_a_capital_after_it_is_no_accessor() {
        assert_eq!(java_role("getfoo"), None);
        assert_eq!(java_role("get"), None);
        assert_eq!(java_role("settle"), None);
        assert_eq!(java_role("island"), None);
        assert_eq!(java_role("foo"), None);
    }

    #[test]
    fn a_kotlin_property_has_the_java_names_kotlinc_gives_it() {
        assert_eq!(
            default_accessors("size"),
            ("getSize".into(), "setSize".into())
        );
        assert_eq!(default_accessors("url"), ("getUrl".into(), "setUrl".into()));
        assert_eq!(default_accessors("isOn"), ("isOn".into(), "setOn".into()));
        // `island` is no `is` form
        assert_eq!(
            default_accessors("island"),
            ("getIsland".into(), "setIsland".into())
        );
    }

    #[test]
    fn types_compare_without_generics_annotations_or_package() {
        assert_eq!(plain_type("java.util.List<String>"), "List");
        assert_eq!(plain_type("@Nullable String"), "String");
        assert_eq!(plain_type("int"), "int");
    }
}
