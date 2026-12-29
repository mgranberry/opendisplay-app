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
    "seal_and_notify",
    "seal_and_notify_or_teardown",
];
const EXCEPTIONS_FILE: &str = "tools/deicide/exceptions.txt";
const RULE: &str = "OD159-GATT";
const CRYPTO_RULE: &str = "OD193-CRYPTO";
const DORMANT_RULE: &str = "OD192-DORMANT";
const EXT_WIRE_RULE: &str = "OD-EXT-WIRE";
const DART_RIVERPOD_RULE: &str = "OD-DART-RIVERPOD";

const FORBIDDEN_FLAG_MANIFESTS: [&str; 7] = [
    "crates/od-ota/Cargo.toml",
    "crates/od-device/Cargo.toml",
    "crates/od-device-ble/Cargo.toml",
    "crates/od-device-net/Cargo.toml",
    "devices/nrf52/Cargo.toml",
    "devices/xiao-nrf52/Cargo.toml",
    "devices/xteink-x4/Cargo.toml",
];

const FORBIDDEN_SCATTERED_CRYPTO_FLAGS: [&str; 10] = [
    "sw-aes",
    "sw-sha256",
    "sw-p256",
    "hw-aes",
    "hw-sha",
    "hw-ecc",
    "hw-aes-ecb",
    "dep:aes",
    "dep:sha2",
    "dep:p256",
];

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

#[derive(Default)]
struct ForbiddenEmbeddedCryptoRefs(Vec<(usize, usize, String)>);

fn is_forbidden_embedded_crypto_ident(ident: &syn::Ident, forbid_sw_sha: bool) -> bool {
    ident == "SoftwareAes128"
        || ident == "verify_block_cipher128_matches_software"
        || ident == "verify_hw_aes_matches_software"
        || ident == "verify_hw_sha256_matches_software"
        || (forbid_sw_sha && ident == "Sha256")
}

impl ForbiddenEmbeddedCryptoRefs {
    fn check_ident(&mut self, ident: &syn::Ident, forbid_sw_sha: bool) {
        if is_forbidden_embedded_crypto_ident(ident, forbid_sw_sha) {
            let start = ident.span().start();
            self.0
                .push((start.line, start.column + 1, ident.to_string()));
        }
    }
}

struct EmbeddedCryptoVisitor {
    forbid_sw_sha: bool,
    hits: ForbiddenEmbeddedCryptoRefs,
}

impl<'ast> Visit<'ast> for EmbeddedCryptoVisitor {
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

    fn visit_path(&mut self, path: &'ast syn::Path) {
        // Allow `esp_hal::sha::Sha256` marker type while rejecting `od_crypto_rust::sha256::Sha256`
        // or `sha2::Sha256` on hardware-SHA targets (`od-esp32`, `xteink-x4`).
        let is_esp_hal_sha = path.segments.iter().any(|seg| {
            seg.ident == "esp_hal"
                || seg.ident == "sha"
                    && path.segments.len() >= 2
                    && path.segments[0].ident == "esp_hal"
        });
        if !is_esp_hal_sha {
            if let Some(last) = path.segments.last() {
                self.hits.check_ident(&last.ident, self.forbid_sw_sha);
            }
        }
        visit::visit_path(self, path);
    }

    fn visit_use_tree(&mut self, tree: &'ast syn::UseTree) {
        fn walk_use(
            tree: &syn::UseTree,
            under_esp_hal: bool,
            forbid_sw_sha: bool,
            hits: &mut ForbiddenEmbeddedCryptoRefs,
        ) {
            match tree {
                syn::UseTree::Path(p) => {
                    let next_esp = under_esp_hal || p.ident == "esp_hal";
                    walk_use(&p.tree, next_esp, forbid_sw_sha, hits);
                }
                syn::UseTree::Name(n) => {
                    if !under_esp_hal {
                        hits.check_ident(&n.ident, forbid_sw_sha);
                    }
                }
                syn::UseTree::Rename(r) => {
                    if !under_esp_hal {
                        hits.check_ident(&r.ident, forbid_sw_sha);
                    }
                }
                syn::UseTree::Group(g) => {
                    for item in &g.items {
                        walk_use(item, under_esp_hal, forbid_sw_sha, hits);
                    }
                }
                syn::UseTree::Glob(_) => {}
            }
        }
        walk_use(tree, false, self.forbid_sw_sha, &mut self.hits);
    }
}

fn scan_embedded_crypto_dir(
    root: &Path,
    dir: &Path,
    findings: &mut Vec<Finding>,
) -> Result<(), String> {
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
                scan_embedded_crypto_dir(root, &path, findings)?;
            }
        } else if ty.is_file() && path.extension().is_some_and(|ext| ext == "rs") {
            let rel_path = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            let forbid_sw_sha = rel_path.starts_with("devices/od-esp32/")
                || rel_path.starts_with("devices/xteink-x4/");
            let source =
                fs::read_to_string(&path).map_err(|err| format!("{}: {err}", path.display()))?;
            let ast =
                syn::parse_file(&source).map_err(|err| format!("{}: {err}", path.display()))?;
            let mut visitor = EmbeddedCryptoVisitor {
                forbid_sw_sha,
                hits: ForbiddenEmbeddedCryptoRefs::default(),
            };
            visitor.visit_file(&ast);
            for (line, column, symbol) in visitor.hits.0 {
                findings.push(Finding {
                    rule: CRYPTO_RULE,
                    rel_path: rel_path.clone(),
                    line,
                    column,
                    message: format!(
                        "forbidden software crypto / on-chip self-test reference `{symbol}` in embedded target; select hardware crypto at compile time inside the platform crate."
                    ),
                });
            }
        }
    }
    Ok(())
}

fn check_crypto_manifests(root: &Path, findings: &mut Vec<Finding>) -> Result<(), String> {
    for rel in FORBIDDEN_FLAG_MANIFESTS {
        let path = root.join(rel);
        if !path.is_file() {
            continue;
        }
        let text = fs::read_to_string(&path).map_err(|err| format!("{}: {err}", path.display()))?;
        let mut in_dev_deps = false;
        for (idx, raw_line) in text.lines().enumerate() {
            let line_no = idx + 1;
            let code = raw_line.split('#').next().unwrap_or("").trim();
            if code.starts_with('[') && code.ends_with(']') {
                in_dev_deps = code.contains("dev-dependencies");
                continue;
            }
            if in_dev_deps || code.is_empty() {
                continue;
            }
            for flag in FORBIDDEN_SCATTERED_CRYPTO_FLAGS {
                let q = format!("\"{flag}\"");
                let slash = format!("/{flag}\"");
                let lhs = format!("{flag} =");
                let lhs_nospace = format!("{flag}=");
                if let Some(col) = code
                    .find(&q)
                    .or_else(|| code.find(&slash))
                    .or_else(|| code.starts_with(&lhs).then_some(0))
                    .or_else(|| code.starts_with(&lhs_nospace).then_some(0))
                {
                    findings.push(Finding {
                        rule: CRYPTO_RULE,
                        rel_path: rel.to_string(),
                        line: line_no,
                        column: col + 1,
                        message: format!(
                            "crypto implementation flag `{flag}` is forbidden outside `crates/od-crypto-rust` and platform chip features (`od-nrf`, `od-esp32`)."
                        ),
                    });
                }
            }
            if rel == "devices/xteink-x4/Cargo.toml"
                && code.starts_with("esp-bootloader-esp-idf")
                && (!code.contains("default-features = false") || code.contains("\"validation\""))
            {
                findings.push(Finding {
                    rule: CRYPTO_RULE,
                    rel_path: rel.to_string(),
                    line: line_no,
                    column: 1,
                    message: "`esp-bootloader-esp-idf` on `xteink-x4` must set `default-features = false` without `validation` so software `sha2` stays out of flash.".to_string(),
                });
            }
        }
    }

    for (rel, forbidden) in [
        ("devices/od-nrf/Cargo.toml", &["sw-aes"][..]),
        ("devices/od-esp32/Cargo.toml", &["sw-aes", "sw-sha256"][..]),
    ] {
        let path = root.join(rel);
        if !path.is_file() {
            continue;
        }
        let text = fs::read_to_string(&path).map_err(|err| format!("{}: {err}", path.display()))?;
        for (idx, raw_line) in text.lines().enumerate() {
            let line_no = idx + 1;
            let code = raw_line.split('#').next().unwrap_or("");
            for flag in forbidden {
                let needle_a = format!("\"{flag}\"");
                let needle_b = format!("/{flag}\"");
                if let Some(col) = code.find(&needle_a).or_else(|| code.find(&needle_b)) {
                    findings.push(Finding {
                        rule: CRYPTO_RULE,
                        rel_path: rel.to_string(),
                        line: line_no,
                        column: col + 1,
                        message: format!(
                            "platform manifest enables software `{flag}` where silicon hardware acceleration exists."
                        ),
                    });
                }
            }
        }
    }

    let trouble_manifest = root.join("vendor/trouble-host/Cargo.toml");
    if trouble_manifest.is_file() {
        let text = fs::read_to_string(&trouble_manifest)
            .map_err(|err| format!("{}: {err}", trouble_manifest.display()))?;
        let mut in_unconditional_deps = false;
        for (idx, raw_line) in text.lines().enumerate() {
            let line_no = idx + 1;
            let code = raw_line.split('#').next().unwrap_or("").trim();
            if code.starts_with('[') && code.ends_with(']') {
                if code == "[dependencies.aes]" {
                    findings.push(Finding {
                        rule: CRYPTO_RULE,
                        rel_path: "vendor/trouble-host/Cargo.toml".to_string(),
                        line: line_no,
                        column: 1,
                        message: "`vendor/trouble-host` must gate `aes` under `[target.'cfg(not(target_os = \"none\"))'.dependencies]` so bare-metal targets use platform hardware AES.".to_string(),
                    });
                }
                in_unconditional_deps = code == "[dependencies]";
                continue;
            }
            if in_unconditional_deps && (code.starts_with("aes ") || code.starts_with("aes=")) {
                findings.push(Finding {
                    rule: CRYPTO_RULE,
                    rel_path: "vendor/trouble-host/Cargo.toml".to_string(),
                    line: line_no,
                    column: 1,
                    message: "`vendor/trouble-host` must gate `aes` under `[target.'cfg(not(target_os = \"none\"))'.dependencies]` so bare-metal targets use platform hardware AES.".to_string(),
                });
            }
        }
    }
    Ok(())
}

#[derive(Default)]
struct RawDormantHalCalls(Vec<(usize, usize, String)>);

impl<'ast> Visit<'ast> for RawDormantHalCalls {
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

    fn visit_expr_path(&mut self, expr: &'ast ExprPath) {
        let len = expr.path.segments.len();
        if len >= 2 {
            let ty = &expr.path.segments[len - 2].ident;
            let ctor = &expr.path.segments[len - 1].ident;
            if (ty == "Qspi" || ty == "Saadc") && ctor.to_string().starts_with("new") {
                let start = ty.span().start();
                self.0
                    .push((start.line, start.column + 1, format!("{ty}::{ctor}")));
            }
        }
        visit::visit_expr_path(self, expr);
    }
}

fn scan_board_dormant_dir(
    root: &Path,
    dir: &Path,
    findings: &mut Vec<Finding>,
) -> Result<(), String> {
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
                scan_board_dormant_dir(root, &path, findings)?;
            }
        } else if ty.is_file() && path.extension().is_some_and(|ext| ext == "rs") {
            let source =
                fs::read_to_string(&path).map_err(|err| format!("{}: {err}", path.display()))?;
            let mut visitor = RawDormantHalCalls::default();
            visitor.visit_file(
                &syn::parse_file(&source).map_err(|err| format!("{}: {err}", path.display()))?,
            );
            let rel_path = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            for (line, column, ctor) in visitor.0 {
                findings.push(Finding {
                    rule: DORMANT_RULE,
                    rel_path: rel_path.clone(),
                    line,
                    column,
                    message: format!(
                        "board crate calls raw non-dormant HAL constructor `{ctor}`. Use the platform `Dormant*` constructor (e.g. `DormantQspi::new_with_jedec_probe`, `od_nrf::adc::init_dormant_saadc`)."
                    ),
                });
            }
        }
    }
    Ok(())
}

#[derive(Default)]
struct HandwrittenWireExtensionConsts(Vec<(usize, usize, String)>);

impl<'ast> Visit<'ast> for HandwrittenWireExtensionConsts {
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

    fn visit_item_const(&mut self, item: &'ast syn::ItemConst) {
        if test_only(&item.attrs) {
            return;
        }
        let name = item.ident.to_string();
        if name.starts_with("CMD_") || name.ends_with("_TLV_ID") {
            let start = item.ident.span().start();
            self.0.push((start.line, start.column + 1, name));
        }
    }
}

fn scan_handwritten_wire_extensions(
    root: &Path,
    dir: &Path,
    findings: &mut Vec<Finding>,
) -> Result<(), String> {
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
                Some("generated" | "vendor" | "target" | "build" | "tests" | "examples")
            ) {
                scan_handwritten_wire_extensions(root, &path, findings)?;
            }
        } else if ty.is_file() && path.extension().is_some_and(|ext| ext == "rs") {
            let source =
                fs::read_to_string(&path).map_err(|err| format!("{}: {err}", path.display()))?;
            let ast =
                syn::parse_file(&source).map_err(|err| format!("{}: {err}", path.display()))?;
            let mut visitor = HandwrittenWireExtensionConsts::default();
            visitor.visit_file(&ast);
            let rel_path = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            for (line, column, name) in visitor.0 {
                findings.push(Finding {
                    rule: EXT_WIRE_RULE,
                    rel_path: rel_path.clone(),
                    line,
                    column,
                    message: format!(
                        "handwritten wire opcode/TLV constant `{name}` is forbidden; discuss with the user first, declare approved Rodie extensions in `specs/rodie_extensions.yaml`, and import from `od_proto::generated::{{wire_constants,tlv_schema,rodie_extensions}}`."
                    ),
                });
            }
        }
    }
    Ok(())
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
                        "raw GATT notification belongs in {SOURCE}/{OWNER}. Use gatt_reply::seal_and_notify_or_teardown, seal_and_notify, or try_notify_bounded."
                    ),
                });
            }
        }
    }
    Ok(())
}

/// Strips Dart `//` line comments and `/* ... */` block comments while
/// preserving newlines and byte offsets so line/column diagnostics stay exact.
fn strip_dart_comments(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let mut in_single_quote = false;
    let mut in_double_quote = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_single_quote {
            out.push(b);
            if b == b'\\' && i + 1 < bytes.len() {
                i += 1;
                out.push(bytes[i]);
            } else if b == b'\'' {
                in_single_quote = false;
            }
            i += 1;
            continue;
        }
        if in_double_quote {
            out.push(b);
            if b == b'\\' && i + 1 < bytes.len() {
                i += 1;
                out.push(bytes[i]);
            } else if b == b'"' {
                in_double_quote = false;
            }
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            out.push(b' ');
            out.push(b' ');
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                out.push(b' ');
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            out.push(b' ');
            out.push(b' ');
            i += 2;
            while i < bytes.len() {
                if bytes[i] == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                    out.push(b' ');
                    out.push(b' ');
                    i += 2;
                    break;
                }
                out.push(if bytes[i] == b'\n' { b'\n' } else { b' ' });
                i += 1;
            }
            continue;
        }
        if b == b'\'' {
            in_single_quote = true;
        } else if b == b'"' {
            in_double_quote = true;
        }
        out.push(b);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| source.to_string())
}

fn find_ident_column(line: &str, ident: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut start = 0;
    while let Some(pos) = line[start..].find(ident) {
        let abs = start + pos;
        let end = abs + ident.len();
        let before_ok =
            abs == 0 || !(bytes[abs - 1].is_ascii_alphanumeric() || bytes[abs - 1] == b'_');
        let after_ok =
            end == bytes.len() || !(bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_');
        if before_ok && after_ok {
            return Some(abs + 1);
        }
        start = abs + 1;
    }
    None
}

fn scan_dart_riverpod_dir(
    root: &Path,
    dir: &Path,
    findings: &mut Vec<Finding>,
) -> Result<(), String> {
    let mut entries = fs::read_dir(dir)
        .map_err(|err| format!("{}: {err}", dir.display()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| err.to_string())?;
    entries.sort_by_key(|e| e.path());
    for entry in entries {
        let path = entry.path();
        if path.is_dir() {
            scan_dart_riverpod_dir(root, &path, findings)?;
        } else if path.extension().is_some_and(|ext| ext == "dart") {
            let rel_path = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            let in_providers_dir = rel_path.starts_with("app/lib/src/providers/");
            let source =
                fs::read_to_string(&path).map_err(|err| format!("{}: {err}", path.display()))?;
            let stripped = strip_dart_comments(&source);
            for (idx, line) in stripped.lines().enumerate() {
                let line_no = idx + 1;
                if let Some(col) = line.find("flutter_riverpod/legacy.dart") {
                    findings.push(Finding {
                        rule: DART_RIVERPOD_RULE,
                        rel_path: rel_path.clone(),
                        line: line_no,
                        column: col + 1,
                        message: "forbidden `flutter_riverpod/legacy.dart` import (POS-06): use Riverpod 2.x Notifier/Provider APIs instead.".to_string(),
                    });
                }
                if let Some(col) = find_ident_column(line, "ChangeNotifierProvider") {
                    findings.push(Finding {
                        rule: DART_RIVERPOD_RULE,
                        rel_path: rel_path.clone(),
                        line: line_no,
                        column: col,
                        message: "forbidden `ChangeNotifierProvider` (POS-06): use `watchExternalChangeNotifier` or a Riverpod `Notifier`.".to_string(),
                    });
                }
                if in_providers_dir {
                    if let Some(col) = find_ident_column(line, "invalidateSelf") {
                        findings.push(Finding {
                            rule: DART_RIVERPOD_RULE,
                            rel_path: rel_path.clone(),
                            line: line_no,
                            column: col,
                            message: "forbidden `invalidateSelf` inside `app/lib/src/providers/` (POS-06): breaks SSOT provider lifecycle and disposes shared controllers.".to_string(),
                        });
                    }
                }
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
    let crates_dir = root.join("crates");
    if crates_dir.is_dir() {
        let mut crate_dirs = fs::read_dir(&crates_dir)
            .map_err(|err| format!("{}: {err}", crates_dir.display()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|err| err.to_string())?;
        crate_dirs.sort_by_key(|e| e.file_name());
        for entry in crate_dirs {
            let src_dir = entry.path().join("src");
            if src_dir.is_dir() {
                scan_handwritten_wire_extensions(root, &src_dir, &mut raw_findings)?;
            }
        }
    }
    let devices_dir = root.join("devices");
    if devices_dir.is_dir() {
        let mut crate_dirs = fs::read_dir(&devices_dir)
            .map_err(|err| format!("{}: {err}", devices_dir.display()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|err| err.to_string())?;
        crate_dirs.sort_by_key(|e| e.file_name());
        for entry in crate_dirs {
            let src_dir = entry.path().join("src");
            if src_dir.is_dir() {
                scan_embedded_crypto_dir(root, &src_dir, &mut raw_findings)?;
                scan_handwritten_wire_extensions(root, &src_dir, &mut raw_findings)?;
                let crate_name = entry.file_name();
                let is_platform_or_bootloader = crate_name
                    .to_str()
                    .is_some_and(|name| name.starts_with("od-") || name.ends_with("-boot"));
                if !is_platform_or_bootloader {
                    scan_board_dormant_dir(root, &src_dir, &mut raw_findings)?;
                }
            }
        }
    }
    check_crypto_manifests(root, &mut raw_findings)?;
    let app_lib_dir = root.join("app/lib");
    if app_lib_dir.is_dir() {
        scan_dart_riverpod_dir(root, &app_lib_dir, &mut raw_findings)?;
    }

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
        fn seal_and_notify() {}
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

    #[test]
    fn od193_rejects_embedded_software_crypto_and_scattered_cargo_flags() {
        let root = temp_repo("od193");
        fs::write(root.0.join(SOURCE).join(OWNER), OWNER_FIXTURE).unwrap();

        let nrf_src = root.0.join("devices/nrf52/src");
        let esp_src = root.0.join("devices/od-esp32/src");
        fs::create_dir_all(&nrf_src).unwrap();
        fs::create_dir_all(&esp_src).unwrap();

        // Clean hardware-only embedded code + dev-only software test passes.
        fs::write(
            nrf_src.join("main.rs"),
            "fn boot() {} #[cfg(test)] mod tests { use od_crypto_rust::SoftwareAes128; }",
        )
        .unwrap();
        fs::write(
            esp_src.join("crypto.rs"),
            "fn hw() { let _ = esp_hal::sha::Sha256::default(); }",
        )
        .unwrap();
        fs::create_dir_all(root.0.join("crates/od-device")).unwrap();
        fs::write(
            root.0.join("crates/od-device/Cargo.toml"),
            "[dependencies]\nod-crypto-rust = { path = \"../od-crypto-rust\", default-features = false }\n[dev-dependencies]\nod-crypto-rust = { path = \"../od-crypto-rust\", features = [\"sw-aes\"] }\n",
        )
        .unwrap();
        assert!(check(&root.0).unwrap().is_empty());

        // 1. SoftwareAes128 or boot self-test in non-test embedded source is rejected.
        fs::write(
            nrf_src.join("main.rs"),
            "fn boot() { let _ = od_crypto_rust::SoftwareAes128; od_nrf::verify_block_cipher128_matches_software(); }",
        )
        .unwrap();
        let findings = check(&root.0).unwrap();
        assert_eq!(findings.len(), 2);
        assert!(findings.iter().all(|f| f.contains("OD193-CRYPTO")));
        fs::write(nrf_src.join("main.rs"), "fn boot() {}").unwrap();

        // 2. Software Sha256 on ESP32 hardware-SHA target is rejected.
        fs::write(
            esp_src.join("crypto.rs"),
            "use od_crypto_rust::sha256::Sha256;",
        )
        .unwrap();
        let findings = check(&root.0).unwrap();
        assert_eq!(findings.len(), 1);
        assert!(findings[0].contains("Sha256"));
        fs::write(esp_src.join("crypto.rs"), "fn hw() {}").unwrap();

        // 3. Scattered sw-* / hw-* flags in od-device or board Cargo.toml are rejected.
        fs::write(
            root.0.join("crates/od-device/Cargo.toml"),
            "[features]\nsw-aes = [\"od-crypto-rust/sw-aes\"]\n",
        )
        .unwrap();
        let findings = check(&root.0).unwrap();
        assert_eq!(findings.len(), 1);
        assert!(findings[0].contains("`sw-aes`"));
        fs::write(
            root.0.join("crates/od-device/Cargo.toml"),
            "[dependencies]\nod-crypto-rust = { path = \"../od-crypto-rust\", default-features = false }\n",
        )
        .unwrap();

        // 4. xteink-x4 esp-bootloader-esp-idf missing `default-features = false` is rejected.
        fs::create_dir_all(root.0.join("devices/xteink-x4")).unwrap();
        fs::write(
            root.0.join("devices/xteink-x4/Cargo.toml"),
            "[dependencies]\nesp-bootloader-esp-idf = { version = \"0.4\", features = [\"esp32c3\"] }\n",
        )
        .unwrap();
        let findings = check(&root.0).unwrap();
        assert_eq!(findings.len(), 1);
        assert!(findings[0].contains("esp-bootloader-esp-idf"));
        fs::write(
            root.0.join("devices/xteink-x4/Cargo.toml"),
            "[dependencies]\nesp-bootloader-esp-idf = { version = \"0.4\", default-features = false, features = [\"esp32c3\"] }\n",
        )
        .unwrap();
        assert!(check(&root.0).unwrap().is_empty());

        // 5. Platform manifests enabling software crypto where silicon hardware exists are rejected.
        fs::create_dir_all(root.0.join("devices/od-nrf")).unwrap();
        fs::write(
            root.0.join("devices/od-nrf/Cargo.toml"),
            "[features]\nnrf52840 = [\"od-crypto-rust/sw-aes\", \"od-crypto-rust/sw-p256\"]\n",
        )
        .unwrap();
        fs::write(
            root.0.join("devices/od-esp32/Cargo.toml"),
            "[features]\nesp32c3 = [\"od-crypto-rust/sw-sha256\", \"od-crypto-rust/sw-p256\"]\n",
        )
        .unwrap();
        let findings = check(&root.0).unwrap();
        assert_eq!(findings.len(), 2);
        assert!(findings
            .iter()
            .any(|f| f.contains("devices/od-nrf/Cargo.toml") && f.contains("`sw-aes`")));
        assert!(findings
            .iter()
            .any(|f| f.contains("devices/od-esp32/Cargo.toml") && f.contains("`sw-sha256`")));
        fs::remove_file(root.0.join("devices/od-nrf/Cargo.toml")).unwrap();
        fs::remove_file(root.0.join("devices/od-esp32/Cargo.toml")).unwrap();

        // 6. vendor/trouble-host re-introducing unconditional `aes` on bare-metal is rejected.
        fs::create_dir_all(root.0.join("vendor/trouble-host")).unwrap();
        fs::write(
            root.0.join("vendor/trouble-host/Cargo.toml"),
            "[dependencies.aes]\nversion = \"0.8.2\"\noptional = true\n",
        )
        .unwrap();
        let findings = check(&root.0).unwrap();
        assert_eq!(findings.len(), 1);
        assert!(findings[0].contains("vendor/trouble-host/Cargo.toml"));
        fs::write(
            root.0.join("vendor/trouble-host/Cargo.toml"),
            "[target.'cfg(not(target_os = \"none\"))'.dependencies.aes]\nversion = \"0.8.2\"\noptional = true\n",
        )
        .unwrap();
        assert!(check(&root.0).unwrap().is_empty());
    }

    #[test]
    fn dormant_rule_forbids_raw_hal_constructors_in_board_crates() {
        let root = temp_repo("dormant");
        fs::write(root.0.join(SOURCE).join(OWNER), OWNER_FIXTURE).unwrap();

        let board_src = root.0.join("devices/nrf52/src");
        let platform_src = root.0.join("devices/od-nrf/src");
        fs::create_dir_all(&board_src).unwrap();
        fs::create_dir_all(&platform_src).unwrap();

        // Platform crates are allowed to call raw HAL constructors inside Dormant* wrappers.
        fs::write(
            platform_src.join("qspi.rs"),
            "fn init() { let _ = Qspi::new(); let _ = Saadc::new(); }",
        )
        .unwrap();
        // Board crates using Dormant* wrappers and test-only raw calls pass.
        fs::write(
            board_src.join("main.rs"),
            "fn boot() { let _ = DormantQspi::new_with_jedec_probe(); let _ = od_nrf::adc::init_dormant_saadc(); }\n#[cfg(test)] mod tests { fn t() { let _ = Saadc::new(); } }",
        )
        .unwrap();
        assert!(check(&root.0).unwrap().is_empty());

        // Board crates calling raw Qspi::new or Saadc::new are rejected.
        fs::write(
            board_src.join("main.rs"),
            "fn boot() { let _ = Qspi::new(); let _ = embassy_nrf::saadc::Saadc::new(); }",
        )
        .unwrap();
        let findings = check(&root.0).unwrap();
        assert_eq!(findings.len(), 2);
        assert!(findings.iter().all(|f| f.contains("OD192-DORMANT")));
    }

    #[test]
    fn ext_wire_rule_forbids_handwritten_opcodes_and_tlv_ids_outside_generated() {
        let root = temp_repo("ext-wire");
        fs::write(root.0.join(SOURCE).join(OWNER), OWNER_FIXTURE).unwrap();

        let generated_dir = root.0.join("crates/od-proto/src/generated");
        let hand_dir = root.0.join("crates/od-device/src");
        fs::create_dir_all(&generated_dir).unwrap();
        fs::create_dir_all(&hand_dir).unwrap();

        // Generated code and re-exports pass.
        fs::write(
            generated_dir.join("rodie_extensions.rs"),
            "pub const CMD_OTA_START: u16 = 0x00A0;\npub const THREAD_DATASET_TLV_ID: u8 = 0xF0;\n",
        )
        .unwrap();
        fs::write(
            hand_dir.join("lib.rs"),
            "pub use od_proto::generated::rodie_extensions::CMD_OTA_START;\n#[cfg(test)] mod tests { const CMD_FAKE: u8 = 0xA9; }\n",
        )
        .unwrap();
        assert!(check(&root.0).unwrap().is_empty());

        // Handwritten CMD_* or *_TLV_ID in production code fails immediately.
        fs::write(
            hand_dir.join("lib.rs"),
            "pub const CMD_INVENTED: u16 = 0x00A6;\npub const FOO_TLV_ID: u8 = 0xF2;\n",
        )
        .unwrap();
        let findings = check(&root.0).unwrap();
        assert_eq!(findings.len(), 2);
        assert!(findings.iter().all(|f| f.contains("OD-EXT-WIRE")));
    }

    #[test]
    fn dart_riverpod_rule_forbids_legacy_imports_and_provider_self_invalidation() {
        let root = temp_repo("dart-riverpod");
        fs::write(root.0.join(SOURCE).join(OWNER), OWNER_FIXTURE).unwrap();

        let providers_dir = root.0.join("app/lib/src/providers");
        let screens_dir = root.0.join("app/lib/src/screens");
        fs::create_dir_all(&providers_dir).unwrap();
        fs::create_dir_all(&screens_dir).unwrap();

        // Doc comments mentioning invalidateSelf or legacy.dart must not false-positive.
        fs::write(
            providers_dir.join("clean.dart"),
            "/// Never call invalidateSelf() or import flutter_riverpod/legacy.dart.\n/* ChangeNotifierProvider is banned */\nimport 'package:flutter_riverpod/flutter_riverpod.dart';\nfinal okProvider = Provider<int>((ref) => 1);\n",
        )
        .unwrap();
        // invalidateSelf outside app/lib/src/providers/ is not blocked by this scoped check.
        fs::write(
            screens_dir.join("screen.dart"),
            "void refresh(dynamic ref) { ref.invalidateSelf(); }\n",
        )
        .unwrap();
        assert!(check(&root.0).unwrap().is_empty());

        // Legacy import + ChangeNotifierProvider + provider invalidateSelf are all rejected.
        fs::write(
            providers_dir.join("bad.dart"),
            "import 'package:flutter_riverpod/legacy.dart';\nfinal legacyP = ChangeNotifierProvider((ref) => Object());\nfinal selfBad = Provider((ref) { ref.invalidateSelf(); return 0; });\n",
        )
        .unwrap();
        let findings = check(&root.0).unwrap();
        assert_eq!(findings.len(), 3);
        assert!(findings.iter().all(|f| f.contains("OD-DART-RIVERPOD")));
        assert!(findings
            .iter()
            .any(|f| f.contains("flutter_riverpod/legacy.dart")));
        assert!(findings
            .iter()
            .any(|f| f.contains("ChangeNotifierProvider")));
        assert!(findings.iter().any(|f| f.contains("invalidateSelf")));
    }
}
