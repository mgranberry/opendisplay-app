use std::{
    fs,
    path::{Path, PathBuf},
    process::ExitCode,
};

use syn::{
    visit::{self, Visit},
    Attribute, ExprMethodCall, ExprPath, ItemMod,
};

const SOURCE: &str = "crates/od-device-ble/src";
const OWNER: &str = "gatt_reply.rs";
const OWNER_APIS: [&str; 3] = [
    "try_notify_bounded",
    "notify_or_teardown",
    "seal_and_notify_or_teardown",
];
const EXCEPTIONS_FILE: &str = "tools/deicide/exceptions.txt";
const RULE: &str = "OD159-GATT";

#[derive(Debug, PartialEq, Eq)]
struct Finding {
    rule: &'static str,
    rel_path: String,
    line: usize,
    column: usize,
    message: String,
}

impl Finding {
    fn format(&self) -> String {
        format!(
            "{}:{}:{}: {}: {}",
            self.rel_path, self.line, self.column, self.rule, self.message
        )
    }
}

#[derive(Debug, PartialEq, Eq)]
struct ExceptionEntry {
    line_no: usize,
    rule: String,
    rel_path: String,
    owner: String,
    reason: String,
    removal_condition: String,
    matched: bool,
}

fn parse_exceptions(content: &str, file_label: &str) -> Result<Vec<ExceptionEntry>, String> {
    let mut entries = Vec::new();
    for (idx, raw_line) in content.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = trimmed.split('|').map(str::trim).collect();
        if parts.len() != 5 || parts.iter().any(|p| p.is_empty()) {
            return Err(format!(
                "{file_label}:{line_no}: malformed exception (expected `RULE | path | owner | reason | removal_condition`)"
            ));
        }
        entries.push(ExceptionEntry {
            line_no,
            rule: parts[0].to_string(),
            rel_path: parts[1].to_string(),
            owner: parts[2].to_string(),
            reason: parts[3].to_string(),
            removal_condition: parts[4].to_string(),
            matched: false,
        });
    }
    Ok(entries)
}

#[derive(Default)]
struct RawNotifyCalls(Vec<(usize, usize)>);

fn cfg_meta_is_test(meta: &syn::Meta) -> bool {
    match meta {
        syn::Meta::Path(path) => path.is_ident("test"),
        syn::Meta::List(list) if list.path.is_ident("all") => list
            .parse_args_with(
                syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
            )
            .is_ok_and(|items| items.iter().any(cfg_meta_is_test)),
        _ => false,
    }
}

fn test_only(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path().is_ident("test")
            || (attr.path().is_ident("cfg")
                && attr
                    .parse_args::<syn::Meta>()
                    .is_ok_and(|meta| cfg_meta_is_test(&meta)))
    })
}

fn is_forbidden_gatt_send(ident: &syn::Ident) -> bool {
    ident == "notify_raw" || ident == "notify" || ident == "indicate_raw" || ident == "indicate"
}

impl RawNotifyCalls {
    fn record(&mut self, ident: &syn::Ident) {
        if is_forbidden_gatt_send(ident) {
            let start = ident.span().start();
            self.0.push((start.line, start.column + 1));
        }
    }
}

impl<'ast> Visit<'ast> for RawNotifyCalls {
    fn visit_item_mod(&mut self, item: &'ast ItemMod) {
        if !test_only(&item.attrs) {
            visit::visit_item_mod(self, item);
        }
    }

    fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
        if !test_only(&item.attrs) {
            visit::visit_item_fn(self, item);
        }
    }

    fn visit_item_impl(&mut self, item: &'ast syn::ItemImpl) {
        if !test_only(&item.attrs) {
            visit::visit_item_impl(self, item);
        }
    }

    fn visit_expr_method_call(&mut self, expr: &'ast ExprMethodCall) {
        self.record(&expr.method);
        visit::visit_expr_method_call(self, expr);
    }

    fn visit_use_name(&mut self, name: &'ast syn::UseName) {
        self.record(&name.ident);
    }

    fn visit_use_rename(&mut self, rename: &'ast syn::UseRename) {
        self.record(&rename.ident);
    }

    fn visit_expr_path(&mut self, expr: &'ast ExprPath) {
        if let Some(last) = expr.path.segments.last() {
            self.record(&last.ident);
        }
        visit::visit_expr_path(self, expr);
    }
}

fn calls(source: &str) -> syn::Result<RawNotifyCalls> {
    let mut visitor = RawNotifyCalls::default();
    visitor.visit_file(&syn::parse_file(source)?);
    Ok(visitor)
}

fn scan(root: &Path, dir: &Path, owner: &Path, findings: &mut Vec<Finding>) -> Result<(), String> {
    let mut entries = fs::read_dir(dir)
        .map_err(|err| format!("{}: {err}", dir.display()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| err.to_string())?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let ty = entry.file_type().map_err(|err| err.to_string())?;
        if ty.is_dir() {
            if !matches!(
                entry.file_name().to_str(),
                Some("generated" | "vendor" | "target" | "build")
            ) {
                scan(root, &path, owner, findings)?;
            }
        } else if ty.is_file() && path.extension().is_some_and(|ext| ext == "rs") && path != owner {
            let source =
                fs::read_to_string(&path).map_err(|err| format!("{}: {err}", path.display()))?;
            let raw = calls(&source).map_err(|err| format!("{}: {err}", path.display()))?;
            let rel_path = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            for (line, column) in raw.0 {
                findings.push(Finding {
                    rule: RULE,
                    rel_path: rel_path.clone(),
                    line,
                    column,
                    message: format!(
                        "raw GATT notification belongs in {SOURCE}/{OWNER}. Use gatt_reply::seal_and_notify_or_teardown, notify_or_teardown, or try_notify_bounded."
                    ),
                });
            }
        }
    }
    Ok(())
}

fn check(root: &Path) -> Result<Vec<String>, String> {
    let source = root.join(SOURCE);
    let owner = source.join(OWNER);
    if !owner.is_file() {
        return Err(format!("{RULE}: missing owner {}", owner.display()));
    }
    let owner_source =
        fs::read_to_string(&owner).map_err(|err| format!("{}: {err}", owner.display()))?;
    let owner_ast =
        syn::parse_file(&owner_source).map_err(|err| format!("{}: {err}", owner.display()))?;
    for api in OWNER_APIS {
        if !owner_ast.items.iter().any(
            |item| matches!(item, syn::Item::Fn(f) if f.sig.ident == api && !test_only(&f.attrs)),
        ) {
            return Err(format!(
                "{RULE}: owner {} is missing `{api}`",
                owner.display()
            ));
        }
    }

    let exceptions_path = root.join(EXCEPTIONS_FILE);
    let mut exceptions = if exceptions_path.is_file() {
        let text = fs::read_to_string(&exceptions_path)
            .map_err(|err| format!("{}: {err}", exceptions_path.display()))?;
        parse_exceptions(&text, EXCEPTIONS_FILE)?
    } else {
        Vec::new()
    };

    let mut raw_findings = Vec::new();
    scan(root, &source, &owner, &mut raw_findings)?;

    let mut diagnostics = Vec::new();
    for finding in raw_findings {
        let mut suppressed = false;
        for exc in &mut exceptions {
            if exc.rule == finding.rule && exc.rel_path == finding.rel_path {
                exc.matched = true;
                suppressed = true;
            }
        }
        if !suppressed {
            diagnostics.push(finding.format());
        }
    }
    for exc in &exceptions {
        if !exc.matched {
            diagnostics.push(format!(
                "{EXCEPTIONS_FILE}:{}: STALE-EXCEPTION: `{}` for `{}` (owner={}, removal={}) matched no live violations; remove it.",
                exc.line_no, exc.rule, exc.rel_path, exc.owner, exc.removal_condition
            ));
        }
    }
    Ok(diagnostics)
}

fn main() -> ExitCode {
    let mut advisory = false;
    let mut root: Option<PathBuf> = None;
    for arg in std::env::args_os().skip(1) {
        if arg == "--advisory" {
            advisory = true;
        } else if root.is_none() {
            root = Some(PathBuf::from(arg));
        } else {
            eprintln!("usage: od-deicide [--advisory] [repo-root]");
            return ExitCode::FAILURE;
        }
    }
    let root = root.unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."));
    match check(&root) {
        Ok(findings) if findings.is_empty() => ExitCode::SUCCESS,
        Ok(findings) => {
            for finding in findings {
                eprintln!("{finding}");
            }
            if advisory {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(err) => {
            eprintln!("{err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rust_syntax_distinguishes_calls_from_text_and_test_mocks() {
        let source = r#"
            // command.notify_raw()
            const EXAMPLE: &str = "command.notify_raw()";
            #[cfg(test)]
            mod tests { fn mock() { command.notify_raw(); command.notify(); } }
            #[cfg(test)]
            fn mock() { gatt::Command::notify_raw(); }
            #[cfg(all(test, feature = "ble"))]
            impl Mock { fn send() { command.notify_raw(); } }
            #[test]
            fn unit_test() { command.notify(); }
            fn renamed_caller() {
                command
                    .notify_raw();
                <Command as Notify>::notify_raw(command);
                command.notify(conn, &val, false);
                command.indicate(conn, &val, false);
            }
        "#;
        assert_eq!(
            calls(source).unwrap().0,
            vec![(14, 22), (15, 38), (16, 25), (17, 25)]
        );
        assert_eq!(
            calls("use gatt::notify_raw as renamed;").unwrap().0.len(),
            1
        );
        assert_eq!(calls("use gatt::notify as renamed;").unwrap().0.len(), 1);
    }

    struct TempDir(PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const OWNER_FIXTURE: &str = "fn try_notify_bounded() { gatt.notify_raw(); }
        fn notify_or_teardown() {}
        fn seal_and_notify_or_teardown() {}";

    fn temp_repo(tag: &str) -> TempDir {
        let dir =
            TempDir(std::env::temp_dir().join(format!("od-deicide-{}-{tag}", std::process::id())));
        fs::create_dir_all(dir.0.join(SOURCE)).unwrap();
        dir
    }

    #[test]
    fn owner_is_allowed_and_sibling_is_rejected() {
        let root = temp_repo("owner");
        let source = root.0.join(SOURCE);
        let owner = source.join(OWNER);
        let sibling = source.join("sibling.rs");
        fs::write(&owner, OWNER_FIXTURE).unwrap();
        assert!(check(&root.0).unwrap().is_empty());
        fs::write(&sibling, "fn wrong_owner() { gatt.notify_raw(); }").unwrap();
        assert_eq!(check(&root.0).unwrap().len(), 1);
        fs::write(&sibling, "fn wrong_owner() { gatt.notify(); }").unwrap();
        assert_eq!(check(&root.0).unwrap().len(), 1);
        fs::remove_file(&sibling).unwrap();
        assert!(check(&root.0).unwrap().is_empty());
        fs::write(&owner, "fn renamed_owner() { gatt.notify_raw(); }").unwrap();
        assert!(check(&root.0).unwrap_err().contains("try_notify_bounded"));
        fs::write(
            &owner,
            OWNER_FIXTURE.replace(
                "fn seal_and_notify_or_teardown",
                "mod nested {} #[cfg(test)] fn seal_and_notify_or_teardown",
            ),
        )
        .unwrap();
        assert!(check(&root.0)
            .unwrap_err()
            .contains("seal_and_notify_or_teardown"));
        fs::rename(&owner, &sibling).unwrap();
        assert!(check(&root.0).unwrap_err().contains("missing owner"));
    }

    #[test]
    fn exceptions_suppress_matching_violations_and_reject_stale_or_malformed_entries() {
        let root = temp_repo("exceptions");
        let source = root.0.join(SOURCE);
        let exc_path = root.0.join(EXCEPTIONS_FILE);
        fs::create_dir_all(exc_path.parent().unwrap()).unwrap();
        fs::write(source.join(OWNER), OWNER_FIXTURE).unwrap();
        let sibling = source.join("legacy.rs");
        fs::write(&sibling, "fn old() { gatt.notify_raw(); }").unwrap();

        // Valid exception suppresses matching violation.
        fs::write(
            &exc_path,
            "# comment\nOD159-GATT | crates/od-device-ble/src/legacy.rs | @ble | migrating | remove in OD-162\n",
        )
        .unwrap();
        assert!(check(&root.0).unwrap().is_empty());

        // Removing the violation turns the exception stale and fails CI.
        fs::remove_file(&sibling).unwrap();
        let stale = check(&root.0).unwrap();
        assert_eq!(stale.len(), 1);
        assert!(stale[0].contains("STALE-EXCEPTION"));

        // Malformed exception (missing removal condition) fails loudly.
        fs::write(
            &exc_path,
            "OD159-GATT | crates/od-device-ble/src/legacy.rs | @ble | migrating\n",
        )
        .unwrap();
        assert!(check(&root.0).unwrap_err().contains("malformed exception"));
    }
}
