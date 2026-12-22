use std::{fs, path::Path, process::ExitCode};

use syn::{
    visit::{self, Visit},
    Attribute, ExprMethodCall, ExprPath, ItemMod,
};

const SOURCE: &str = "crates/od-device-ble/src";
const OWNER: &str = "gatt_reply.rs";
const OWNER_FN: &str = "try_notify_bounded";
const RULE: &str = "OD159-GATT";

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

#[derive(Default)]
struct OwnerApiCheck {
    has_owner_fn: bool,
}

impl<'ast> Visit<'ast> for OwnerApiCheck {
    fn visit_item_mod(&mut self, item: &'ast ItemMod) {
        if !test_only(&item.attrs) {
            visit::visit_item_mod(self, item);
        }
    }

    fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
        if !test_only(&item.attrs) && item.sig.ident == OWNER_FN {
            self.has_owner_fn = true;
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

fn scan(dir: &Path, owner: &Path, findings: &mut Vec<String>) -> Result<(), String> {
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
                scan(&path, owner, findings)?;
            }
        } else if ty.is_file() && path.extension().is_some_and(|ext| ext == "rs") && path != owner {
            let source =
                fs::read_to_string(&path).map_err(|err| format!("{}: {err}", path.display()))?;
            let raw = calls(&source).map_err(|err| format!("{}: {err}", path.display()))?;
            for (line, column) in raw.0 {
                findings.push(format!(
                    "{}:{line}:{column}: {RULE}: raw GATT notification belongs in {SOURCE}/{OWNER}. Use gatt_reply::seal_and_notify_or_teardown, notify_or_teardown, or {OWNER_FN}.",
                    path.display()
                ));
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
    let mut owner_check = OwnerApiCheck::default();
    owner_check.visit_file(&owner_ast);
    if !owner_check.has_owner_fn {
        return Err(format!(
            "{RULE}: owner {} is missing `{OWNER_FN}`",
            owner.display()
        ));
    }
    let mut findings = Vec::new();
    scan(&source, &owner, &mut findings)?;
    Ok(findings)
}

fn main() -> ExitCode {
    let root = std::env::args_os()
        .nth(1)
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."));
    match check(&root) {
        Ok(findings) if findings.is_empty() => ExitCode::SUCCESS,
        Ok(findings) => {
            for finding in findings {
                eprintln!("{finding}");
            }
            ExitCode::FAILURE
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

    struct TempDir(std::path::PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn owner_is_allowed_and_sibling_is_rejected() {
        let root = TempDir(std::env::temp_dir().join(format!("od-deicide-{}", std::process::id())));
        let source = root.0.join(SOURCE);
        fs::create_dir_all(&source).unwrap();
        let owner = source.join(OWNER);
        let sibling = source.join("sibling.rs");
        fs::write(&owner, "fn try_notify_bounded() { gatt.notify_raw(); }").unwrap();
        assert!(check(&root.0).unwrap().is_empty());
        fs::write(&sibling, "fn wrong_owner() { gatt.notify_raw(); }").unwrap();
        assert_eq!(check(&root.0).unwrap().len(), 1);
        fs::write(&sibling, "fn wrong_owner() { gatt.notify(); }").unwrap();
        assert_eq!(check(&root.0).unwrap().len(), 1);
        fs::remove_file(&sibling).unwrap();
        assert!(check(&root.0).unwrap().is_empty());
        fs::write(&owner, "fn renamed_owner() { gatt.notify_raw(); }").unwrap();
        assert!(check(&root.0).unwrap_err().contains("try_notify_bounded"));
        fs::rename(&owner, &sibling).unwrap();
        assert!(check(&root.0).unwrap_err().contains("missing owner"));
    }
}
