//! A small stand-in for Go's flag package: `-x v`, `--x v`, `-x=v`, bool
//! flags without a value, parsing stops at the first non-flag argument.

use std::collections::HashMap;

pub struct Def {
    pub name: &'static str,
    pub is_bool: bool,
    pub default: &'static str,
    pub usage: &'static str,
}

pub const fn flag(name: &'static str, default: &'static str, usage: &'static str) -> Def {
    Def {
        name,
        is_bool: false,
        default,
        usage,
    }
}

pub const fn switch(name: &'static str, usage: &'static str) -> Def {
    Def {
        name,
        is_bool: true,
        default: "false",
        usage,
    }
}

pub struct Flags {
    vals: HashMap<&'static str, Vec<String>>,
    defs: &'static [Def],
    set: &'static str,
    pub rest: Vec<String>,
}

fn usage(set: &str, defs: &[Def]) {
    eprintln!("Usage of {set}:");
    for d in defs {
        if d.is_bool {
            eprintln!("  -{}\n    \t{}", d.name, d.usage);
        } else if d.default.is_empty() || d.default == "0" {
            eprintln!("  -{} value\n    \t{}", d.name, d.usage);
        } else {
            eprintln!(
                "  -{} value\n    \t{} (default {:?})",
                d.name, d.usage, d.default
            );
        }
    }
}

fn fail(set: &str, defs: &[Def], msg: &str) -> ! {
    eprintln!("{msg}");
    usage(set, defs);
    std::process::exit(2)
}

pub fn parse(set: &'static str, defs: &'static [Def], args: &[String]) -> Flags {
    let mut vals: HashMap<&'static str, Vec<String>> = HashMap::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--" {
            i += 1;
            break;
        }
        if !a.starts_with('-') || a == "-" {
            break;
        }
        let s = a.strip_prefix("--").unwrap_or(&a[1..]);
        let (name, inline) = match s.split_once('=') {
            Some((n, v)) => (n, Some(v.to_string())),
            None => (s, None),
        };
        let Some(def) = defs.iter().find(|d| d.name == name) else {
            if name == "h" || name == "help" {
                usage(set, defs);
                std::process::exit(0);
            }
            fail(
                set,
                defs,
                &format!("flag provided but not defined: -{name}"),
            );
        };
        let v = if def.is_bool {
            match inline.as_deref() {
                None | Some("true" | "1" | "t" | "T" | "TRUE" | "True") => "true".to_string(),
                Some("false" | "0" | "f" | "F" | "FALSE" | "False") => "false".to_string(),
                Some(v) => fail(
                    set,
                    defs,
                    &format!("invalid boolean value {v:?} for -{name}: parse error"),
                ),
            }
        } else if let Some(v) = inline {
            v
        } else {
            i += 1;
            match args.get(i) {
                Some(v) => v.clone(),
                None => fail(set, defs, &format!("flag needs an argument: -{name}")),
            }
        };
        vals.entry(def.name).or_default().push(v);
        i += 1;
    }
    Flags {
        vals,
        defs,
        set,
        rest: args[i..].to_vec(),
    }
}

impl Flags {
    fn def(&self, name: &str) -> &Def {
        self.defs
            .iter()
            .find(|d| d.name == name)
            .expect("flag defined")
    }

    /// Last value given, or the default.
    pub fn str(&self, name: &str) -> String {
        self.vals
            .get(name)
            .and_then(|v| v.last().cloned())
            .unwrap_or_else(|| self.def(name).default.to_string())
    }

    pub fn int(&self, name: &str) -> i64 {
        let v = self.str(name);
        v.parse().unwrap_or_else(|_| {
            fail(
                self.set,
                self.defs,
                &format!("invalid value {v:?} for flag -{name}: parse error"),
            )
        })
    }

    pub fn bool(&self, name: &str) -> bool {
        self.str(name) == "true"
    }

    pub fn all(&self, name: &str) -> Vec<String> {
        self.vals.get(name).cloned().unwrap_or_default()
    }
}
