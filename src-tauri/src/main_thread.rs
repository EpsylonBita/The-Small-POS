//! Access to Tauri from native workers.
use serde::Serialize;
use std::sync::OnceLock;
use tauri::ipc::{CommandArg, CommandItem, InvokeError};
use tauri::{AppHandle, Emitter, Manager, State};

// Wry 2.12.3's Context is marked Send/Sync, but cloning or dropping it
// updates tao's non-atomic Rc. AppHandle, Window and Webview all carry
// this context. Keep one process-lifetime handle created by setup on the
// event loop. Workers borrow only its state manager and event-loop proxy.
// Window lookup, native window operations and emitting all run on the loop.
static APP: OnceLock<AppHandle> = OnceLock::new();

pub(crate) fn install(app: &AppHandle) {
    APP.get_or_init(|| app.clone());
}

/// For existing helpers that only borrow managed state or paths. Never clone
/// this handle or use it for window lookup or events from a worker.
pub(crate) fn shared() -> &'static AppHandle {
    APP.get()
        .expect("Tauri setup has installed the worker bridge")
}

pub(crate) fn state<T: Send + Sync + 'static>() -> State<'static, T> {
    shared().state()
}

pub(crate) fn run(task: impl FnOnce(&AppHandle) + Send + 'static) -> tauri::Result<()> {
    let app = APP.get().ok_or(tauri::Error::FailedToReceiveMessage)?;
    app.run_on_main_thread(move || task(app))
}

/// Sends a UI operation to the event loop and returns its plain result.
pub(crate) async fn call<T: Send + 'static>(
    task: impl FnOnce(&AppHandle) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    run(move |app| {
        let _ = tx.send(task(app));
    })
    .map_err(|error| error.to_string())?;
    rx.await.map_err(|error| error.to_string())?
}

/// A window command carries its trusted IPC origin as a label. Looking up
/// the owned Window is deferred until the event loop executes the operation.
pub(crate) struct InvokingWindow(String);

impl CommandArg<'_, tauri::Wry> for InvokingWindow {
    fn from_command(command: CommandItem<'_, tauri::Wry>) -> Result<Self, InvokeError> {
        Ok(Self(
            command
                .message
                .webview_ref()
                .window_ref()
                .label()
                .to_owned(),
        ))
    }
}

impl InvokingWindow {
    pub(crate) async fn call<T: Send + 'static>(
        self,
        task: impl FnOnce(tauri::Window) -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        call(move |app| {
            let window = app.get_window(&self.0).ok_or("Window no longer exists")?;
            task(window)
        })
        .await
    }
}

pub(crate) struct InvokingWebview(String);

impl CommandArg<'_, tauri::Wry> for InvokingWebview {
    fn from_command(command: CommandItem<'_, tauri::Wry>) -> Result<Self, InvokeError> {
        Ok(Self(command.message.webview_ref().label().to_owned()))
    }
}

impl InvokingWebview {
    pub(crate) fn label(&self) -> &str {
        &self.0
    }
}

/// Queue a best-effort notification. Only queue admission is returned.
pub(crate) fn emit<S: Serialize + Clone + Send + 'static>(
    event: &str,
    payload: S,
) -> tauri::Result<()> {
    let event = event.to_owned();
    run(move |app| {
        if let Err(error) = app.emit(&event, payload) {
            tracing::warn!(%event, %error, "Could not emit native event");
        }
    })
}

/// Return Tauri's emission result to a worker whose next action depends on it.
/// The worker must release application locks before waiting for the event loop.
/// Wry executes the queued task inline when the caller is already on that loop.
pub(crate) fn emit_confirmed<S: Serialize + Clone + Send + 'static>(
    event: &str,
    payload: S,
) -> tauri::Result<()> {
    let app = APP.get().ok_or(tauri::Error::FailedToReceiveMessage)?;
    let event = event.to_owned();
    wait_for_emission(
        |task| app.run_on_main_thread(task),
        move || app.emit(&event, payload),
    )
}

fn wait_for_emission(
    queue: impl FnOnce(Box<dyn FnOnce() + Send>) -> tauri::Result<()>,
    emit: impl FnOnce() -> tauri::Result<()> + Send + 'static,
) -> tauri::Result<()> {
    let (sender, receiver) = std::sync::mpsc::channel();
    queue(Box::new(move || {
        let _ = sender.send(emit());
    }))?;
    receiver
        .recv()
        .map_err(|_| tauri::Error::FailedToReceiveMessage)?
}

#[cfg(test)]
mod tests {
    #[test]
    fn queued_emission_returns_the_emit_error() {
        let emitted = super::wait_for_emission(
            |task| {
                task();
                Ok(())
            },
            || Err(tauri::Error::FailedToReceiveMessage),
        );
        assert!(matches!(emitted, Err(tauri::Error::FailedToReceiveMessage)));
    }

    use std::{collections::BTreeSet, fs, path::Path};
    use syn::visit::{self, Visit};

    fn path_name(path: &syn::Path) -> Option<String> {
        path.segments
            .last()
            .map(|segment| segment.ident.to_string())
    }

    fn handle_type(ty: &syn::Type) -> bool {
        let syn::Type::Path(path) = ty else {
            return false;
        };
        matches!(
            path_name(&path.path).as_deref(),
            Some("AppHandle" | "Window" | "Webview" | "WebviewWindow")
        )
    }

    fn is_worker(name: &str) -> bool {
        matches!(
            name,
            "spawn"
                | "spawn_blocking"
                | "run_blocking_command"
                | "run_on_main_thread"
                | "run_print_list_jobs_blocking"
                | "run_printer_ipc_blocking"
                | "run_guarded_printer_ipc_blocking"
        )
    }

    #[derive(Default)]
    struct UsedNames {
        referenced: BTreeSet<String>,
        cloned: BTreeSet<String>,
    }

    impl<'ast> Visit<'ast> for UsedNames {
        fn visit_expr_path(&mut self, expr: &'ast syn::ExprPath) {
            if let Some(ident) = expr.path.get_ident() {
                self.referenced.insert(ident.to_string());
            }
            visit::visit_expr_path(self, expr);
        }

        fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
            if call.method == "clone" {
                if let syn::Expr::Path(path) = &*call.receiver {
                    if let Some(name) = path.path.get_ident() {
                        self.cloned.insert(name.to_string());
                    }
                }
            }
            visit::visit_expr_method_call(self, call);
        }
    }

    struct WorkerCaptures {
        owned: BTreeSet<String>,
        borrowed: BTreeSet<String>,
        captured: BTreeSet<String>,
    }

    impl WorkerCaptures {
        fn check_worker_args<'ast>(
            &mut self,
            name: &str,
            args: impl Iterator<Item = &'ast syn::Expr>,
        ) {
            if !is_worker(name) {
                return;
            }
            for expression in args {
                if !matches!(expression, syn::Expr::Closure(_) | syn::Expr::Async(_)) {
                    continue;
                }
                let mut names = UsedNames::default();
                names.visit_expr(expression);
                self.captured
                    .extend(self.owned.intersection(&names.referenced).cloned());
                self.captured.extend(
                    self.borrowed
                        .intersection(&names.cloned)
                        .map(|name| format!("{name}.clone()")),
                );
            }
        }
    }

    impl<'ast> Visit<'ast> for WorkerCaptures {
        fn visit_local(&mut self, local: &'ast syn::Local) {
            // Include typed locals and clones of owned parameters. Borrowed bridge
            // handles and cloned Arc-managed state are intentionally valid.
            match &local.pat {
                syn::Pat::Type(typed) if handle_type(&typed.ty) => {
                    if let syn::Pat::Ident(name) = &*typed.pat {
                        self.owned.insert(name.ident.to_string());
                    }
                }
                syn::Pat::Ident(name) => {
                    if let Some(init) = &local.init {
                        if let syn::Expr::Call(call) = &*init.expr {
                            if matches!(&*call.func, syn::Expr::Path(path)
                                if path.path.segments.iter().rev().take(2)
                                    .map(|segment| &segment.ident).eq(["shared", "main_thread"]))
                            {
                                self.borrowed.insert(name.ident.to_string());
                            }
                        }
                    }
                    let call = local.init.as_ref().and_then(|init| match &*init.expr {
                        syn::Expr::MethodCall(call) => Some(call),
                        _ => None,
                    });
                    if call.is_some_and(|call| {
                        call.method == "clone"
                            && matches!(&*call.receiver, syn::Expr::Path(path)
                                if path.path.get_ident().is_some_and(|id| self.owned.contains(&id.to_string()) || self.borrowed.contains(&id.to_string())))
                    }) {
                        self.owned.insert(name.ident.to_string());
                    }
                }
                _ => {}
            }
            visit::visit_local(self, local);
        }

        fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
            if let syn::Expr::Path(path) = &*call.func {
                if let Some(name) = path_name(&path.path) {
                    self.check_worker_args(&name, call.args.iter());
                }
            }
            visit::visit_expr_call(self, call);
        }

        fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
            self.check_worker_args(&call.method.to_string(), call.args.iter());
            visit::visit_expr_method_call(self, call);
        }
    }

    #[derive(Default)]
    struct NativeHandleScan(BTreeSet<String>);

    impl NativeHandleScan {
        fn check_function(&mut self, signature: &syn::Signature, block: &syn::Block) {
            let owned = signature
                .inputs
                .iter()
                .filter_map(|arg| {
                    let syn::FnArg::Typed(arg) = arg else {
                        return None;
                    };
                    let syn::Pat::Ident(name) = &*arg.pat else {
                        return None;
                    };
                    handle_type(&arg.ty).then(|| name.ident.to_string())
                })
                .collect();
            let borrowed = signature
                .inputs
                .iter()
                .filter_map(|arg| {
                    let syn::FnArg::Typed(arg) = arg else {
                        return None;
                    };
                    let syn::Pat::Ident(name) = &*arg.pat else {
                        return None;
                    };
                    let syn::Type::Reference(reference) = &*arg.ty else {
                        return None;
                    };
                    handle_type(&reference.elem).then(|| name.ident.to_string())
                })
                .collect();
            let mut scan = WorkerCaptures {
                owned,
                borrowed,
                captured: BTreeSet::new(),
            };
            scan.visit_block(block);
            for variable in scan.captured {
                self.0.insert(format!("{}::{variable}", signature.ident));
            }
        }
    }

    fn test_only(attrs: &[syn::Attribute]) -> bool {
        attrs.iter().any(|attribute| {
            attribute.path().is_ident("cfg")
                && attribute
                    .parse_args::<syn::Ident>()
                    .is_ok_and(|ident| ident == "test")
        })
    }

    impl<'ast> Visit<'ast> for NativeHandleScan {
        fn visit_item_mod(&mut self, module: &'ast syn::ItemMod) {
            if !test_only(&module.attrs) {
                visit::visit_item_mod(self, module);
            }
        }
        fn visit_item_fn(&mut self, function: &'ast syn::ItemFn) {
            if !test_only(&function.attrs) {
                self.check_function(&function.sig, &function.block);
                visit::visit_item_fn(self, function);
            }
        }
        fn visit_impl_item_fn(&mut self, function: &'ast syn::ImplItemFn) {
            if !test_only(&function.attrs) {
                self.check_function(&function.sig, &function.block);
                visit::visit_impl_item_fn(self, function);
            }
        }
    }

    fn scan_sources(root: &Path, directory: &Path, captures: &mut BTreeSet<String>) {
        for entry in fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                scan_sources(root, &path, captures);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                let source = fs::read_to_string(&path).unwrap();
                let syntax = syn::parse_file(&source)
                    .unwrap_or_else(|error| panic!("could not parse {}: {error}", path.display()));
                let mut scan = NativeHandleScan::default();
                scan.visit_file(&syntax);
                let relative = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                captures.extend(
                    scan.0
                        .into_iter()
                        .map(|capture| format!("{relative}::{capture}")),
                );
            }
        }
    }

    #[test]
    fn native_worker_scan_detects_handle_capture_and_accepts_bridge_borrows() {
        let source = syn::parse_str::<syn::File>(
            r#"
            async fn printer_add(app: tauri::AppHandle) {
                run_blocking_command("printer_add", move || app.state::<DbState>()).await;
            }
            fn background(app: AppHandle) {
                let copy = app.clone();
                tokio::spawn(async move { copy.state::<DbState>(); });
            }
            fn safe() {
                let app = crate::main_thread::shared();
                tokio::task::spawn_blocking(move || app.state::<DbState>());
            }
            fn borrowed_clone(app: &AppHandle) {
                tokio::task::spawn_blocking(move || app.clone());
            }
        "#,
        )
        .unwrap();
        let mut scan = NativeHandleScan::default();
        scan.visit_file(&source);
        assert_eq!(
            scan.0,
            [
                "background::copy",
                "borrowed_clone::app.clone()",
                "printer_add::app"
            ]
            .map(String::from)
            .into()
        );
    }

    #[test]
    fn native_workers_do_not_add_owned_handle_captures() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut found = BTreeSet::new();
        scan_sources(&root, &root, &mut found);
        // Existing captures outside the print, shift, and Z work remain tracked
        // individually. Removing a legacy capture never permits a new one.
        let existing = include_str!("../tests/fixtures/native-handle-worker-captures.txt")
            .lines()
            .filter(|line| !line.starts_with('#') && !line.is_empty())
            .map(String::from)
            .collect::<BTreeSet<_>>();
        let added: Vec<_> = found.difference(&existing).collect();
        assert!(
            added.is_empty(),
            "native workers capture owned Tauri handles: {added:#?}"
        );
    }
}
