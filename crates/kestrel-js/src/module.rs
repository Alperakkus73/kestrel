//! ES2024 Module Loader, Relative/URL Specifier Resolution, and Dependency Collector
//! (`100% safe Rust`, `Send + Sync`).

use ahash::AHashMap;

use crate::ast::{Program, Stmt};

/// Host-pluggable ES Module resolver and source loader (`Send + Sync`).
pub trait ModuleLoader: Send + Sync {
    /// Resolve `specifier` (e.g. `"./math.js"`, `"../util.js"`, `"https://cdn.example/a.mjs"`)
    /// relative to `referrer` into a canonical cache key / module URL.
    fn resolve(&self, referrer: Option<&str>, specifier: &str) -> Result<String, String>;

    /// Load the UTF-8 JavaScript module source for a resolved specifier.
    fn load(&self, resolved_specifier: &str) -> Result<String, String>;
}

/// Built-in in-memory ES Module registry (supports `./`, `../`, absolute paths, and `https://` URLs).
#[derive(Debug, Default, Clone)]
pub struct InMemoryModuleLoader {
    modules: AHashMap<String, String>,
}

impl InMemoryModuleLoader {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, specifier: impl Into<String>, source: impl Into<String>) {
        let key = normalize_module_specifier(&specifier.into());
        self.modules.insert(key, source.into());
    }

    pub fn get(&self, resolved: &str) -> Option<&str> {
        self.modules.get(resolved).map(String::as_str)
    }
}

impl ModuleLoader for InMemoryModuleLoader {
    fn resolve(&self, referrer: Option<&str>, specifier: &str) -> Result<String, String> {
        Ok(resolve_specifier(referrer, specifier))
    }

    fn load(&self, resolved_specifier: &str) -> Result<String, String> {
        self.modules
            .get(resolved_specifier)
            .cloned()
            .ok_or_else(|| format!("Cannot find module '{resolved_specifier}'"))
    }
}

/// Resolve a module specifier relative to an optional referrer path or URL.
pub fn resolve_specifier(referrer: Option<&str>, specifier: &str) -> String {
    let spec = specifier.trim();
    if spec.starts_with("http://")
        || spec.starts_with("https://")
        || spec.starts_with("file://")
        || spec.starts_with("kestrel://")
    {
        return normalize_url_like(spec);
    }
    if spec.starts_with('/') {
        if let Some(ref_str) = referrer {
            if let Some(origin) = extract_origin(ref_str) {
                return normalize_url_like(&format!("{origin}{spec}"));
            }
        }
        return normalize_path(spec);
    }
    if spec.starts_with("./") || spec.starts_with("../") {
        if let Some(ref_str) = referrer {
            if let Some(origin) = extract_origin(ref_str) {
                let path_part = &ref_str[origin.len()..];
                let base_dir = parent_dir(path_part);
                let joined = format!("{base_dir}/{spec}");
                return format!("{origin}{}", normalize_path(&joined));
            }
            let base_dir = parent_dir(ref_str);
            let joined = if base_dir.is_empty() {
                spec.to_owned()
            } else {
                format!("{base_dir}/{spec}")
            };
            return normalize_path(&joined);
        }
        return normalize_path(spec);
    }
    // Bare specifier (e.g. "react", "lodash/debounce", "math.js")
    normalize_module_specifier(spec)
}

pub fn normalize_module_specifier(spec: &str) -> String {
    let s = spec.trim();
    if s.starts_with("http://")
        || s.starts_with("https://")
        || s.starts_with("file://")
        || s.starts_with("kestrel://")
    {
        normalize_url_like(s)
    } else if s.starts_with('/') || s.starts_with("./") || s.starts_with("../") {
        normalize_path(s)
    } else {
        s.to_owned()
    }
}

fn extract_origin(url: &str) -> Option<&str> {
    let scheme_end = url.find("://")?;
    let after_scheme = scheme_end + 3;
    let host_end = url[after_scheme..]
        .find('/')
        .map(|i| after_scheme + i)
        .unwrap_or(url.len());
    Some(&url[..host_end])
}

fn normalize_url_like(url: &str) -> String {
    if let Some(origin) = extract_origin(url) {
        let rest = &url[origin.len()..];
        let (path_part, suffix) = match rest.find(['?', '#']) {
            Some(idx) => (&rest[..idx], &rest[idx..]),
            None => (rest, ""),
        };
        let norm = normalize_path(if path_part.is_empty() { "/" } else { path_part });
        format!("{origin}{norm}{suffix}")
    } else {
        url.to_owned()
    }
}

fn parent_dir(path: &str) -> &str {
    let clean = match path.find(['?', '#']) {
        Some(idx) => &path[..idx],
        None => path,
    };
    match clean.rfind('/') {
        Some(0) => "/",
        Some(idx) => &clean[..idx],
        None => "",
    }
}

fn normalize_path(path: &str) -> String {
    let leading_slash = path.starts_with('/');
    let mut stack: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if !stack.is_empty() && *stack.last().unwrap() != ".." {
                    stack.pop();
                } else if !leading_slash {
                    stack.push("..");
                }
            }
            other => stack.push(other),
        }
    }
    let joined = stack.join("/");
    if leading_slash {
        format!("/{joined}")
    } else {
        joined
    }
}

/// Collect unique static dependency specifiers in source declaration order.
pub fn collect_module_dependencies(program: &Program) -> Vec<String> {
    let mut deps = Vec::new();
    for stmt in &program.body {
        let src = match stmt {
            Stmt::Import { source, .. } => Some(source),
            Stmt::ExportNamed {
                source: Some(source),
                ..
            } => Some(source),
            Stmt::ExportAll { source, .. } => Some(source),
            _ => None,
        };
        if let Some(s) = src {
            if !deps.iter().any(|existing| existing == s) {
                deps.push(s.clone());
            }
        }
    }
    deps
}
