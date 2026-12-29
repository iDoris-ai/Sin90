//! `domain-os.yml`'s `operations:` against the routes `http::router()` really
//! registers (Agent24 COMPONENT-SPEC-v1 甲.6 #8, rulings J-11 / J-A7).
//!
//! The declaration is closed: the kernel proxy answers any `method + path`
//! that is not listed with 404 `operation_not_declared`. So a route added to
//! `router()` without a matching entry is a route nobody can reach through
//! Agent24, and an entry without a route is a promise the module cannot keep.
//! This file fails on either, and pins the access levels J-A7 decided:
//! GET is `read`; clearing data, restoring a backup, importing, and exporting
//! everything are `confirm`; every other write is `write`.
//!
//! Routes are read from the source with `syn` (axum cannot list a router's
//! routes); every declared entry is then sent to the real router to prove it
//! is routed (neither axum's bare 404 nor a 405).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde::Deserialize;
use syn::visit::Visit;
use tower::ServiceExt;

use sin90::http::{router, ActorKeys, EventSink, Sin90State};
use sin90::store::Sin90Store;

/// J-A7: the only operations that need a presence confirmation on every call.
const CONFIRM: [(&str, &str); 4] = [
    ("POST", "/data/export"),
    ("POST", "/data/import"),
    ("POST", "/data/reset"),
    ("POST", "/data/restore-backup"),
];

/// Routes under the kernel's reserved prefix. The proxy refuses them from
/// shells whatever the manifest says, and the manifest may not declare them.
const RESERVED: &str = "/_a24";

/// Files other than `src/http/mod.rs` allowed to build routes, each compiled
/// only with the `test-hooks` feature (never in a release package), so they
/// are not shell operations. Checked against `src/adapter_agent24/mod.rs`.
const TEST_HOOKS_ROUTERS: [&str; 2] = ["kernel_roundtrip", "reconciler_debug"];

const METHODS: [&str; 5] = ["get", "post", "put", "patch", "delete"];

#[derive(Deserialize)]
struct Manifest {
    operations: Vec<Operation>,
}

#[derive(Deserialize)]
struct Operation {
    name: String,
    method: String,
    path: String,
    access: String,
    #[serde(default)]
    summary: Option<String>,
}

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn declared() -> Vec<Operation> {
    let text = std::fs::read_to_string(root().join("domain-os.yml")).unwrap();
    let manifest: Manifest = serde_yaml::from_str(&text).expect("domain-os.yml parses");
    manifest.operations
}

/// `(METHOD, path)` for every `.route(path, get(..).post(..))` inside
/// `fn router` of `src/http/mod.rs`.
fn registered() -> Vec<(String, String)> {
    let text = std::fs::read_to_string(root().join("src/http/mod.rs")).unwrap();
    let file = syn::parse_file(&text).unwrap();
    let router_fn = file
        .items
        .iter()
        .find_map(|item| match item {
            syn::Item::Fn(f) if f.sig.ident == "router" => Some(f),
            _ => None,
        })
        .expect("src/http/mod.rs has fn router");
    let mut routes = Routes::default();
    routes.visit_item_fn(router_fn);
    assert!(
        routes.0.len() > 10,
        "found only {} routes in router(); the scan is broken",
        routes.0.len()
    );
    routes.0
}

#[derive(Default)]
struct Routes(Vec<(String, String)>);

impl<'ast> Visit<'ast> for Routes {
    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        if call.method == "route" {
            let mut args = call.args.iter();
            let path = match args.next() {
                Some(syn::Expr::Lit(syn::ExprLit {
                    lit: syn::Lit::Str(s),
                    ..
                })) => s.value(),
                _ => panic!("route() with a non-literal path; this scan reads literals only"),
            };
            let methods = methods_of(args.next().expect("route() has a method router"));
            assert!(!methods.is_empty(), "route {path} registers no method");
            for m in methods {
                self.0.push((m.to_uppercase(), path.clone()));
            }
        }
        syn::visit::visit_expr_method_call(self, call);
    }
}

/// The HTTP methods of a method router: `post(h)`, `get(a).patch(b)`,
/// `post(h).layer(..)`. Arguments (the handlers) are not looked into.
fn methods_of(expr: &syn::Expr) -> Vec<String> {
    match expr {
        syn::Expr::Call(call) => match &*call.func {
            syn::Expr::Path(p) => {
                let name = p.path.segments.last().unwrap().ident.to_string();
                if METHODS.contains(&name.as_str()) {
                    vec![name]
                } else {
                    panic!("unexpected method router call {name}()")
                }
            }
            _ => panic!("unexpected method router expression"),
        },
        syn::Expr::MethodCall(call) => {
            let mut out = methods_of(&call.receiver);
            let name = call.method.to_string();
            if METHODS.contains(&name.as_str()) {
                out.push(name);
            }
            out
        }
        syn::Expr::Paren(p) => methods_of(&p.expr),
        _ => panic!("unexpected method router expression"),
    }
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// Every declared operation has a real route and every shell-reachable route
/// is declared exactly once.
#[test]
fn every_route_is_declared_exactly_once_and_every_declaration_is_a_route() {
    let ops = declared();
    let mut seen: BTreeMap<(String, String), Vec<&str>> = BTreeMap::new();
    for op in &ops {
        seen.entry((op.method.clone(), op.path.clone()))
            .or_default()
            .push(&op.name);
    }
    let duplicated: Vec<_> = seen.iter().filter(|(_, names)| names.len() > 1).collect();
    assert!(
        duplicated.is_empty(),
        "declared more than once: {duplicated:?}"
    );

    let routes: BTreeSet<(String, String)> = registered()
        .into_iter()
        .filter(|(_, path)| !path.starts_with(RESERVED))
        .collect();
    let declared: BTreeSet<(String, String)> = seen.into_keys().collect();

    let undeclared: Vec<_> = routes.difference(&declared).collect();
    assert!(
        undeclared.is_empty(),
        "routes in src/http/mod.rs with no entry in domain-os.yml operations \
         (the kernel would answer them 404 operation_not_declared): {undeclared:?}"
    );
    let phantom: Vec<_> = declared.difference(&routes).collect();
    assert!(
        phantom.is_empty(),
        "entries in domain-os.yml operations with no route in src/http/mod.rs: {phantom:?}"
    );
}

/// J-A7: exactly the four whole-store operations are `confirm` (with the
/// summary the kernel shows), GET is `read`, every other write is `write`.
#[test]
fn access_levels_follow_j_a7() {
    let confirm: BTreeSet<(&str, &str)> = CONFIRM.into_iter().collect();
    for op in declared() {
        let key = (op.method.as_str(), op.path.as_str());
        let want = if confirm.contains(&key) {
            "confirm"
        } else if op.method == "GET" {
            "read"
        } else {
            "write"
        };
        assert_eq!(
            op.access, want,
            "{} ({} {}) must be {want}, is {}",
            op.name, op.method, op.path, op.access
        );
        if want == "confirm" {
            assert!(
                op.summary.as_deref().is_some_and(|s| !s.trim().is_empty()),
                "{} is confirm and needs a summary",
                op.name
            );
        }
    }
    let declared_confirm: BTreeSet<(String, String)> = declared()
        .into_iter()
        .filter(|op| op.access == "confirm")
        .map(|op| (op.method, op.path))
        .collect();
    let expected: BTreeSet<(String, String)> = CONFIRM
        .iter()
        .map(|(m, p)| ((*m).to_owned(), (*p).to_owned()))
        .collect();
    assert_eq!(declared_confirm, expected, "the confirm set is J-A7's four");
}

/// No router is built outside `src/http/mod.rs` except the `test-hooks` ones,
/// so the scan above sees every route a release package serves.
#[test]
fn routes_are_built_only_in_http_mod() {
    let mut files = Vec::new();
    rust_files(&root().join("src"), &mut files);
    let http_mod = root().join("src/http/mod.rs");
    for file in files {
        if file == http_mod {
            continue;
        }
        let text = std::fs::read_to_string(&file).unwrap();
        if !text.contains(".route(") {
            continue;
        }
        let stem = file.file_stem().unwrap().to_string_lossy().into_owned();
        assert!(
            TEST_HOOKS_ROUTERS.contains(&stem.as_str()),
            "{} builds routes; declare them in domain-os.yml operations and \
             extend this test to scan the file",
            file.display()
        );
    }
    let adapter = std::fs::read_to_string(root().join("src/adapter_agent24/mod.rs")).unwrap();
    for stem in TEST_HOOKS_ROUTERS {
        assert!(
            adapter.contains(&format!(
                "#[cfg(feature = \"test-hooks\")]\npub mod {stem};"
            )),
            "{stem} must stay test-hooks only to be left out of operations"
        );
    }
}

struct NoSink;
impl EventSink for NoSink {
    fn emit(&self, _: &str, _: serde_json::Map<String, serde_json::Value>) {}
}

/// Every declared entry reaches a handler of the real router: not axum's
/// bare 404 (no such path) and not 405 (path without that method). Sent
/// without an actor key and with an empty body, so writes stop at the key
/// check or the body parse.
#[tokio::test]
async fn every_declared_operation_is_routed() {
    let store = Sin90Store::open_memory().await.unwrap();
    let state = Sin90State::new(
        store,
        Arc::new(NoSink),
        ActorKeys {
            human: "probe-human".into(),
            automation: "probe-automation".into(),
        },
    );
    let app = router(state, true);
    let mut unrouted = Vec::new();
    for op in declared() {
        let path: String = op
            .path
            .split('/')
            .map(|s| if s.starts_with('{') { "probe-id" } else { s })
            .collect::<Vec<_>>()
            .join("/");
        let req = Request::builder()
            .method(op.method.as_str())
            .uri(&path)
            .body(Body::empty())
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let body = res.into_body().collect().await.unwrap().to_bytes();
        if status == StatusCode::METHOD_NOT_ALLOWED
            || (status == StatusCode::NOT_FOUND && body.is_empty())
        {
            unrouted.push(format!("{} {} {path} -> {status}", op.name, op.method));
        }
    }
    assert!(unrouted.is_empty(), "declared but not routed: {unrouted:?}");
}
