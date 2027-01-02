// ES module graphs in the standard's three steps: every module in the graph is instantiated
// with its export bindings first, imports and re-exports are then resolved against those
// bindings (so import cycles link), and modules run after their dependencies

use super::compiler::ModuleCode;
use super::*;

const ASYNC_EVAL_DONE: u64 = u64::MAX;

// nested code shares its module's allocation, even when two modules have the same base url
#[derive(Clone)]
pub(super) struct ModuleId(pub(super) Rc<AppUrl>);

impl PartialEq for ModuleId {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for ModuleId {}

impl std::hash::Hash for ModuleId {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&Rc::as_ptr(&self.0), state);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ModuleStatus {
    Linked,
    Evaluating,
    EvaluatingAsync,
    Evaluated,
}

pub(super) struct CyclicModule {
    pub(super) url: AppUrl,
    pub(super) code: Rc<compiler::Code>,
    pub(super) scope: vm::ScopeRef,
    pub(super) dependencies: Vec<(String, bool)>,
    pub(super) has_tla: bool,
    pub(super) status: ModuleStatus,
    pub(super) dfs_index: Option<u32>,
    pub(super) dfs_ancestor_index: Option<u32>,
    pub(super) cycle_root: Option<String>,
    pub(super) async_eval_order: Option<u64>,
    pub(super) pending_async_deps: usize,
    pub(super) async_parent_modules: Vec<String>,
    pub(super) top_level_capability: Option<PromiseHandle>,
    pub(super) evaluation_error: Option<Value>,
}

impl CyclicModule {
    fn is_async_evaluating(&self) -> bool {
        self.async_eval_order
            .is_some_and(|order| order != ASYNC_EVAL_DONE)
    }

    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        tracer.mark_scope(self.scope.clone());
        if let Some(promise) = &self.top_level_capability {
            tracer.trace_promise(promise);
        }
        if let Some(error) = &self.evaluation_error {
            tracer.trace_value(error);
        }
    }
}

pub(super) struct PendingDynamicImport {
    pub(super) base_url: Option<AppUrl>,
    pub(super) specifier: String,
    pub(super) type_attribute: Option<Value>,
    pub(super) source_phase: bool,
    pub(super) defer_phase: bool,
    pub(super) result: PromiseHandle,
}

impl PendingDynamicImport {
    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        if let Some(attr) = &self.type_attribute {
            tracer.trace_value(attr);
        }
        tracer.trace_promise(&self.result);
    }
}

pub(super) struct DynamicImportWait {
    pub(super) remaining: Cell<usize>,
    pub(super) settled: Cell<bool>,
    pub(super) namespace: ModuleNamespace,
    pub(super) defer_phase: bool,
    pub(super) result: PromiseHandle,
}

impl DynamicImportWait {
    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        for value in self.namespace.values.values() {
            tracer.trace_value(value);
        }
        if let Some(obj) = self.namespace.object.borrow().as_ref() {
            tracer.trace_value(obj);
        }
        if let Some(obj) = self.namespace.deferred_object.borrow().as_ref() {
            tracer.trace_value(obj);
        }
        tracer.trace_promise(&self.result);
    }
}

struct ModuleRecord {
    url: AppUrl,
    module: Option<ModuleCode>,
    scope: Option<vm::ScopeRef>,
    // the module's own exports, as binding cells in its scope or synthetic values
    locals: BTreeMap<String, Value>,
    // each specifier this module requested, in source order, with kind, deferred flag, and key
    dependencies: Vec<(String, ast::ImportKind, bool, String)>,
    evaluated: bool,
    module_source: Option<Value>,
}

impl ModuleRecord {
    fn dependency(&self, specifier: &str, kind: &ast::ImportKind) -> Option<&str> {
        self.dependencies
            .iter()
            .find(|(requested, k, _, _)| requested == specifier && k == kind)
            .map(|(_, _, _, key)| key.as_str())
    }
}

pub(super) fn module_cache_key(url: &impl std::fmt::Display, kind: &ast::ImportKind) -> String {
    match kind {
        ast::ImportKind::Script => url.to_string(),
        ast::ImportKind::Json => format!("json:{url}"),
        ast::ImportKind::Text => format!("text:{url}"),
        ast::ImportKind::Bytes => format!("bytes:{url}"),
        ast::ImportKind::Unsupported(other) => format!("{other}:{url}"),
    }
}

// the modules a document has loaded, by address, and how far each has run
#[derive(Default)]
pub(super) struct ModuleMap {
    pub(super) cache: BTreeMap<String, ModuleNamespace>,
    pub(super) cyclic: HashMap<String, CyclicModule>,
}

impl ModuleMap {
    pub(super) fn trace(&self, tracer: &mut heap::Tracer) {
        for namespace in self.cache.values() {
            for value in namespace.values.values() {
                tracer.trace_value(value);
            }
            if let Some(object) = namespace.object.borrow().as_ref() {
                tracer.trace_value(object);
            }
            if let Some(object) = namespace.deferred_object.borrow().as_ref() {
                tracer.trace_value(object);
            }
            if let Some(source) = &namespace.module_source {
                tracer.trace_value(source);
            }
        }
        for module in self.cyclic.values() {
            module.trace(tracer);
        }
    }
}

struct ModuleRequest {
    id: Option<u64>,
    url: String,
    from: (AppUrl, &'static str),
    reference: String,
}

type FetchedScripts = HashMap<String, (AppUrl, ModuleCode)>;

// only compiled code crosses parser turns, so no partly linked bindings are visible to scripts
pub(crate) struct ModuleDownloads {
    root: Result<ModuleCode, ScriptError>,
    key: String,
    url: AppUrl,
    pending: Vec<ModuleRequest>,
    requested: HashSet<String>,
    fetched: FetchedScripts,
}

impl ModuleRequest {
    fn waiting(&self, runtime: &ScriptRuntime) -> bool {
        self.id.is_some_and(|id| runtime.request_pending(id))
    }
}

impl ModuleDownloads {
    pub(crate) fn waiting(&self, runtime: &ScriptRuntime) -> bool {
        !self.pending.is_empty() && self.pending.iter().all(|request| request.waiting(runtime))
    }

    fn dependencies(
        runtime: &ScriptRuntime,
        loader: &impl ModuleSourceLoader,
        module: &ModuleCode,
        url: &AppUrl,
        root: &str,
        requested: &mut HashSet<String>,
    ) -> Vec<ModuleRequest> {
        let mut pending = Vec::new();
        for (specifier, kind, _) in &module.requested {
            if *kind != ast::ImportKind::Script {
                continue;
            }
            let mapped = runtime.import_map.resolve(specifier, url);
            let target = mapped.as_deref().unwrap_or(specifier);
            let Ok(asked) = url.resolve(target) else {
                continue;
            };
            let request = asked.to_string();
            if asked.is_web()
                && request != root
                && !runtime.modules.cache.contains_key(&request)
                && requested.insert(request.clone())
            {
                pending.push(ModuleRequest {
                    id: loader.read_ahead(url, target),
                    url: request,
                    from: (url.clone(), runtime.client(None).1),
                    reference: target.to_owned(),
                });
            }
        }
        pending
    }

    pub(crate) fn poll(
        &mut self,
        runtime: &mut ScriptRuntime,
        loader: &mut ModuleLoader<'_>,
        can_yield: bool,
    ) -> bool {
        let _heap = heap::enter(runtime.heap_id);
        let mut i = 0;
        while i < self.pending.len() {
            let item = &self.pending[i];
            if runtime.modules.cache.contains_key(&item.url) {
                self.pending.swap_remove(i);
                continue;
            }
            if can_yield && item.waiting(runtime) {
                i += 1;
                continue;
            }
            let request = self.pending.swap_remove(i);
            let result = loader
                .load_requested_script(&request.from, &request.reference)
                .and_then(|(url, source)| Ok((url, compiler::compile_module_cached(&source)?)));
            let (url, module) = match result {
                Ok(pair) => pair,
                Err(error) => {
                    self.root = Err(error);
                    return true;
                }
            };
            // the request identifies the module, the response locates its dependencies
            let key = request.url;
            self.pending.extend(Self::dependencies(
                runtime,
                loader,
                &module,
                &url,
                &self.key,
                &mut self.requested,
            ));
            self.fetched.insert(key, (url, module));
        }
        self.pending.is_empty()
    }
}

#[derive(Default)]
pub(super) struct ModuleGraph {
    fetched: Option<FetchedScripts>,
    records: HashMap<String, ModuleRecord>,
    // a shared import can be reached through another module before its first importer reads it
    pending_scripts: HashMap<String, (AppUrl, String)>,
    // keys in the order they were instantiated
    order: Vec<String>,
    namespaces: HashMap<String, ModuleNamespace>,
}

enum ExportResolution {
    Found(Value),
    Ambiguous,
    NotFound,
}

fn same_export_binding(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (
            Value::Binding(a) | Value::ConstBinding(a),
            Value::Binding(b) | Value::ConstBinding(b),
        ) => Rc::ptr_eq(a, b),
        _ => super::operations::same_value(left, right),
    }
}

impl ScriptRuntime {
    pub(super) fn execute_module_graph<L: ModuleSourceLoader>(
        &mut self,
        source: &str,
        url: AppUrl,
        key: Option<String>,
        loader: &mut L,
    ) -> Result<ModuleNamespace, ScriptError> {
        let (namespace, promises) =
            self.load_and_start_module_graph(source, url, key, loader, false)?;
        self.finish_module_graph(namespace, promises)
    }

    pub(super) fn finish_module_graph(
        &mut self,
        namespace: ModuleNamespace,
        promises: Vec<PromiseHandle>,
    ) -> Result<ModuleNamespace, ScriptError> {
        for promise in &promises {
            promise.borrow_mut().handled = true;
        }
        let root_base = self.temp_roots.len();
        for promise in &promises {
            self.temp_roots.push(Value::Promise(promise.clone()));
        }
        let drained = self.drain_microtasks();
        self.temp_roots.truncate(root_base);
        drained?;
        for promise in &promises {
            if let PromiseOutcome::Rejected(reason) = promise.borrow().outcome.clone() {
                return Err(self.throw_value(reason));
            }
        }
        for promise in promises {
            if matches!(promise.borrow().outcome, PromiseOutcome::Pending) {
                let report = self.native_function(
                    Native::Promise(Rc::new(promises::PromiseFunction::ReportModuleFailure)),
                    "",
                    1,
                );
                if let Value::Promise(derived) = self.promise_then(promise, None, Some(&report))? {
                    derived.borrow_mut().handled = true;
                }
            }
        }
        Ok(namespace)
    }

    // a module that has no address of its own, such as an inline one or one from a data: URL,
    // is kept under the key given for it and resolves what it imports against url
    pub(super) fn load_and_start_module_graph<L: ModuleSourceLoader>(
        &mut self,
        source: &str,
        url: AppUrl,
        key: Option<String>,
        loader: &mut L,
        defer_phase: bool,
    ) -> Result<(ModuleNamespace, Vec<PromiseHandle>), ScriptError> {
        let key = key.unwrap_or_else(|| url.to_string());
        if !self.modules.cache.contains_key(&key) {
            let module = compiler::compile_module_cached(source)?;
            self.install_graph(ModuleGraph::default(), module, url, &key, loader)?;
        }
        let promises = self.start_cached_module_evaluation(&key, defer_phase);
        Ok((self.modules.cache[&key].clone(), promises))
    }

    fn install_graph(
        &mut self,
        mut graph: ModuleGraph,
        module: ModuleCode,
        url: AppUrl,
        key: &str,
        loader: &mut impl ModuleSourceLoader,
    ) -> Result<(), ScriptError> {
        self.instantiate(&mut graph, module, url, key.to_owned(), loader)?;
        self.link(&mut graph)?;
        let keys = graph.order.clone();
        for current in &keys {
            let mut namespace = graph
                .namespaces
                .remove(current)
                .unwrap_or_else(|| ModuleNamespace::with_key(current.as_str(), BTreeMap::new()));
            if let Some(record) = graph.records.get(current) {
                namespace.module_source = record.module_source.clone();
            }
            self.modules.cache.insert(current.clone(), namespace);
        }
        for current in &keys {
            if let Some(record) = graph.records.remove(current)
                && !record.evaluated
                && let (Some(module), Some(scope)) = (record.module, record.scope)
            {
                let deps = record
                    .dependencies
                    .into_iter()
                    .map(|(_, _, deferred, dep_key)| (dep_key, deferred))
                    .collect();
                self.modules.cyclic.insert(
                    current.clone(),
                    CyclicModule {
                        url: record.url,
                        code: module.code,
                        scope,
                        dependencies: deps,
                        has_tla: module.has_tla,
                        status: ModuleStatus::Linked,
                        dfs_index: None,
                        dfs_ancestor_index: None,
                        cycle_root: None,
                        async_eval_order: None,
                        pending_async_deps: 0,
                        async_parent_modules: Vec::new(),
                        top_level_capability: None,
                        evaluation_error: None,
                    },
                );
            }
        }
        Ok(())
    }

    pub(crate) fn run_page_module(
        &mut self,
        source: &str,
        url: AppUrl,
        key: Option<String>,
        loader: &mut ModuleLoader<'_>,
        pending: Option<&mut Option<Box<ModuleDownloads>>>,
    ) -> Result<(), ScriptError> {
        let Some(pending) = pending else {
            return self.execute_module_reporting(source, url, key, loader);
        };
        let _heap = heap::enter(self.heap_id);
        let key = key.unwrap_or_else(|| url.to_string());
        if self.modules.cache.contains_key(&key) {
            return self.execute_module_reporting(source, url, Some(key), loader);
        }
        let root = compiler::compile_module_cached(source);
        let mut downloads = Box::new(ModuleDownloads {
            root,
            key,
            url,
            requested: HashSet::default(),
            fetched: HashMap::default(),
            pending: Vec::new(),
        });
        if let Ok(module) = &downloads.root {
            downloads.pending = ModuleDownloads::dependencies(
                self,
                loader,
                module,
                &downloads.url,
                &downloads.key,
                &mut downloads.requested,
            );
        }
        if downloads.pending.is_empty() {
            return self.execute_downloaded_module(*downloads, loader);
        }
        *pending = Some(downloads);
        Ok(())
    }

    pub(crate) fn execute_downloaded_module(
        &mut self,
        downloads: ModuleDownloads,
        loader: &mut impl ModuleSourceLoader,
    ) -> Result<(), ScriptError> {
        let _heap = heap::enter(self.heap_id);
        let ModuleDownloads {
            key,
            url,
            root,
            fetched,
            ..
        } = downloads;
        let outcome = (|| {
            if !self.modules.cache.contains_key(&key) {
                let graph = ModuleGraph {
                    fetched: Some(fetched),
                    ..ModuleGraph::default()
                };
                self.install_graph(graph, root?, url, &key, loader)?;
            }
            let promises = self.start_cached_module_evaluation(&key, false);
            self.finish_module_graph(self.modules.cache[&key].clone(), promises)
        })();
        self.report_module_result(outcome)
    }

    pub(super) fn start_cached_module_evaluation(
        &mut self,
        key: &str,
        defer_phase: bool,
    ) -> Vec<PromiseHandle> {
        if defer_phase {
            let mut async_deps = Vec::new();
            self.gather_async_transitive(key, &mut HashSet::default(), &mut async_deps);
            async_deps
                .into_iter()
                .map(|dep| self.evaluate_cyclic_module(&dep))
                .collect()
        } else {
            vec![self.evaluate_cyclic_module(key)]
        }
    }

    fn is_module_scc_evaluated(&self, key: &str) -> bool {
        let Some(rec) = self.modules.cyclic.get(key) else {
            return true;
        };
        if let Some(root) = &rec.cycle_root {
            self.modules
                .cyclic
                .get(root)
                .is_none_or(|root_rec| root_rec.status == ModuleStatus::Evaluated)
        } else {
            rec.status == ModuleStatus::Evaluated
        }
    }

    fn gather_async_transitive(
        &self,
        key: &str,
        seen: &mut HashSet<String>,
        out: &mut Vec<String>,
    ) {
        if !seen.insert(key.to_string()) {
            return;
        }
        let Some(rec) = self.modules.cyclic.get(key) else {
            return;
        };
        if rec.status == ModuleStatus::Evaluating || self.is_module_scc_evaluated(key) {
            return;
        }
        if rec.has_tla {
            if !out.iter().any(|existing| existing == key) {
                out.push(key.to_string());
            }
            return;
        }
        for (dep, _) in &rec.dependencies {
            self.gather_async_transitive(dep, seen, out);
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn evaluate_cyclic_module(&mut self, key: &str) -> PromiseHandle {
        let Some(target) = self.modules.cyclic.get(key).map(|rec| {
            if matches!(
                rec.status,
                ModuleStatus::EvaluatingAsync | ModuleStatus::Evaluated
            ) {
                rec.cycle_root.clone().unwrap_or_else(|| key.to_string())
            } else {
                key.to_string()
            }
        }) else {
            return self.fulfilled_promise(Value::Undefined);
        };
        if let Some(existing) = self
            .modules
            .cyclic
            .get(&target)
            .and_then(|rec| rec.top_level_capability.clone())
        {
            return existing;
        }
        let capability = Self::pending_promise();
        if let Some(rec) = self.modules.cyclic.get_mut(&target) {
            rec.top_level_capability = Some(capability.clone());
        }
        let mut stack = Vec::new();
        match self.inner_module_evaluation(&target, &mut stack, 0) {
            Err(error) => {
                let reason = self.take_thrown(error);
                for member in stack {
                    if let Some(rec) = self.modules.cyclic.get_mut(&member) {
                        rec.status = ModuleStatus::Evaluated;
                        rec.evaluation_error = Some(reason.clone());
                        if rec.cycle_root.is_none() {
                            rec.cycle_root = Some(target.clone());
                        }
                    }
                }
                if let Some(rec) = self.modules.cyclic.get_mut(&target) {
                    rec.status = ModuleStatus::Evaluated;
                    rec.evaluation_error = Some(reason.clone());
                    if rec.cycle_root.is_none() {
                        rec.cycle_root = Some(target.clone());
                    }
                }
                self.settle_promise(&capability, PromiseOutcome::Rejected(reason));
            }
            Ok(_) => {
                let still_async = self
                    .modules
                    .cyclic
                    .get(&target)
                    .is_some_and(CyclicModule::is_async_evaluating);
                if !still_async {
                    self.settle_promise(&capability, PromiseOutcome::Fulfilled(Value::Undefined));
                }
            }
        }
        capability
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn inner_module_evaluation(
        &mut self,
        key: &str,
        stack: &mut Vec<String>,
        mut index: u32,
    ) -> Result<u32, ScriptError> {
        let Some(status) = self.modules.cyclic.get(key).map(|rec| rec.status) else {
            return Ok(index);
        };
        match status {
            ModuleStatus::Evaluated => {
                if let Some(error) = self.modules.cyclic[key].evaluation_error.clone() {
                    return Err(self.throw_value(error));
                }
                return Ok(index);
            }
            ModuleStatus::Evaluating | ModuleStatus::EvaluatingAsync => return Ok(index),
            ModuleStatus::Linked => {}
        }
        {
            let rec = self
                .modules
                .cyclic
                .get_mut(key)
                .expect("module checked above");
            rec.status = ModuleStatus::Evaluating;
            rec.dfs_index = Some(index);
            rec.dfs_ancestor_index = Some(index);
            rec.pending_async_deps = 0;
        }
        index += 1;
        stack.push(key.to_string());

        let deps = self.modules.cyclic[key].dependencies.clone();
        let mut evaluation_list = Vec::new();
        for (dep_key, is_deferred) in deps {
            if is_deferred {
                let mut additional = Vec::new();
                self.gather_async_transitive(&dep_key, &mut HashSet::default(), &mut additional);
                for item in additional {
                    if !evaluation_list.contains(&item) {
                        evaluation_list.push(item);
                    }
                }
            } else if !evaluation_list.contains(&dep_key) {
                evaluation_list.push(dep_key);
            }
        }

        for req in evaluation_list {
            index = self.inner_module_evaluation(&req, stack, index)?;
            let Some(req_status) = self.modules.cyclic.get(&req).map(|rec| rec.status) else {
                continue;
            };
            let effective_req = if req_status == ModuleStatus::Evaluating {
                let req_anc = self.modules.cyclic[&req]
                    .dfs_ancestor_index
                    .expect("evaluating module has ancestor index");
                if let Some(cur) = self.modules.cyclic.get_mut(key) {
                    let prev = cur.dfs_ancestor_index.unwrap_or(req_anc);
                    cur.dfs_ancestor_index = Some(prev.min(req_anc));
                }
                req
            } else {
                let root = self.modules.cyclic[&req]
                    .cycle_root
                    .clone()
                    .unwrap_or_else(|| req.clone());
                if let Some(error) = self
                    .modules
                    .cyclic
                    .get(&root)
                    .and_then(|rec| rec.evaluation_error.clone())
                {
                    return Err(self.throw_value(error));
                }
                root
            };
            if self
                .modules
                .cyclic
                .get(&effective_req)
                .is_some_and(CyclicModule::is_async_evaluating)
            {
                if let Some(cur) = self.modules.cyclic.get_mut(key) {
                    cur.pending_async_deps += 1;
                }
                if let Some(dep_rec) = self.modules.cyclic.get_mut(&effective_req) {
                    dep_rec.async_parent_modules.push(key.to_string());
                }
            }
        }

        let (pending_async_deps, has_tla) = {
            let rec = &self.modules.cyclic[key];
            (rec.pending_async_deps, rec.has_tla)
        };
        if pending_async_deps > 0 || has_tla {
            let order = self.next_async_eval_order;
            self.next_async_eval_order += 1;
            if let Some(rec) = self.modules.cyclic.get_mut(key) {
                rec.async_eval_order = Some(order);
            }
            if pending_async_deps == 0 {
                self.execute_async_module(key)?;
            }
        } else {
            let (code, scope, url) = {
                let rec = &self.modules.cyclic[key];
                (rec.code.clone(), rec.scope.clone(), rec.url.clone())
            };
            let _ = self.run_module_code_step(code, scope, url)?;
        }

        let is_scc_root = {
            let rec = &self.modules.cyclic[key];
            rec.dfs_ancestor_index == rec.dfs_index
        };
        if is_scc_root {
            loop {
                let popped = stack.pop().expect("scc root is on stack");
                if let Some(rec) = self.modules.cyclic.get_mut(&popped) {
                    rec.cycle_root = Some(key.to_string());
                    if rec.async_eval_order.is_none() {
                        rec.status = ModuleStatus::Evaluated;
                    } else {
                        rec.status = ModuleStatus::EvaluatingAsync;
                    }
                }
                if popped == key {
                    break;
                }
            }
        }
        Ok(index)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn execute_async_module(&mut self, key: &str) -> Result<(), ScriptError> {
        let (code, scope, url) = {
            let rec = &self.modules.cyclic[key];
            (rec.code.clone(), rec.scope.clone(), rec.url.clone())
        };
        let promise = match self.run_module_code_step(code, scope, url) {
            Ok(Some(promise)) => promise,
            Ok(None) => self.fulfilled_promise(Value::Undefined),
            Err(error) => {
                let reason = self.take_thrown(error);
                let rejected = self.rejected_promise_value(reason);
                rejected.borrow_mut().handled = true;
                rejected
            }
        };
        let on_fulfilled = self.native_function(
            Native::Promise(Rc::new(promises::PromiseFunction::ModuleAsyncStep(
                key.to_string(),
                false,
            ))),
            "",
            1,
        );
        let on_rejected = self.native_function(
            Native::Promise(Rc::new(promises::PromiseFunction::ModuleAsyncStep(
                key.to_string(),
                true,
            ))),
            "",
            1,
        );
        let derived = self.promise_then(promise, Some(&on_fulfilled), Some(&on_rejected))?;
        if let Value::Promise(p) = derived {
            p.borrow_mut().handled = true;
        }
        Ok(())
    }

    pub(super) fn step_async_module(
        &mut self,
        key: &str,
        rejected: bool,
        reason: Value,
    ) -> Result<Value, ScriptError> {
        if rejected {
            self.async_module_execution_rejected(key, reason);
        } else {
            self.async_module_execution_fulfilled(key)?;
        }
        Ok(Value::Undefined)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn gather_available_ancestors(&mut self, key: &str, exec_list: &mut Vec<String>) {
        let parents = self
            .modules
            .cyclic
            .get(key)
            .map(|rec| rec.async_parent_modules.clone())
            .unwrap_or_default();
        for parent in parents {
            if exec_list.contains(&parent) {
                continue;
            }
            let root_has_error = self
                .modules
                .cyclic
                .get(&parent)
                .and_then(|rec| rec.cycle_root.as_deref())
                .and_then(|root| self.modules.cyclic.get(root))
                .is_some_and(|root_rec| root_rec.evaluation_error.is_some());
            if root_has_error {
                continue;
            }
            let (ready, has_tla) = {
                let Some(rec) = self.modules.cyclic.get_mut(&parent) else {
                    continue;
                };
                rec.pending_async_deps = rec.pending_async_deps.saturating_sub(1);
                (rec.pending_async_deps == 0, rec.has_tla)
            };
            if ready {
                exec_list.push(parent.clone());
                if !has_tla {
                    self.gather_available_ancestors(&parent, exec_list);
                }
            }
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn async_module_execution_fulfilled(&mut self, key: &str) -> Result<(), ScriptError> {
        let cap = {
            let Some(rec) = self.modules.cyclic.get_mut(key) else {
                return Ok(());
            };
            if rec.status == ModuleStatus::Evaluated {
                return Ok(());
            }
            rec.async_eval_order = Some(ASYNC_EVAL_DONE);
            rec.status = ModuleStatus::Evaluated;
            rec.top_level_capability.clone()
        };
        if let Some(cap) = cap {
            self.settle_promise(&cap, PromiseOutcome::Fulfilled(Value::Undefined));
        }
        let mut exec_list = Vec::new();
        self.gather_available_ancestors(key, &mut exec_list);
        exec_list.sort_by_key(|k| {
            self.modules
                .cyclic
                .get(k)
                .and_then(|rec| rec.async_eval_order)
                .unwrap_or(u64::MAX)
        });
        for item in exec_list {
            let Some((status, has_tla)) = self
                .modules
                .cyclic
                .get(&item)
                .map(|rec| (rec.status, rec.has_tla))
            else {
                continue;
            };
            if status == ModuleStatus::Evaluated {
                continue;
            }
            if has_tla {
                self.execute_async_module(&item)?;
            } else {
                let (code, scope, url) = {
                    let rec = &self.modules.cyclic[&item];
                    (rec.code.clone(), rec.scope.clone(), rec.url.clone())
                };
                match self.run_module_code_step(code, scope, url) {
                    Err(error) => {
                        let reason = self.take_thrown(error);
                        self.async_module_execution_rejected(&item, reason);
                    }
                    Ok(_) => {
                        let cap = {
                            let rec = self.modules.cyclic.get_mut(&item).expect("module exists");
                            rec.async_eval_order = Some(ASYNC_EVAL_DONE);
                            rec.status = ModuleStatus::Evaluated;
                            rec.top_level_capability.clone()
                        };
                        if let Some(cap) = cap {
                            self.settle_promise(&cap, PromiseOutcome::Fulfilled(Value::Undefined));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn async_module_execution_rejected(&mut self, key: &str, error: Value) {
        let (cap, parents) = {
            let Some(rec) = self.modules.cyclic.get_mut(key) else {
                return;
            };
            if rec.status == ModuleStatus::Evaluated {
                return;
            }
            rec.evaluation_error = Some(error.clone());
            rec.status = ModuleStatus::Evaluated;
            rec.async_eval_order = Some(ASYNC_EVAL_DONE);
            (
                rec.top_level_capability.clone(),
                rec.async_parent_modules.clone(),
            )
        };
        if let Some(cap) = cap {
            self.settle_promise(&cap, PromiseOutcome::Rejected(error.clone()));
        }
        for parent in parents {
            self.async_module_execution_rejected(&parent, error.clone());
        }
    }

    fn ready_for_sync_execution(&self, key: &str, seen: &mut HashSet<String>) -> bool {
        if !seen.insert(key.to_string()) {
            return true;
        }
        let Some(rec) = self.modules.cyclic.get(key) else {
            return true;
        };
        if self.is_module_scc_evaluated(key) {
            return true;
        }
        if matches!(
            rec.status,
            ModuleStatus::Evaluating | ModuleStatus::EvaluatingAsync
        ) {
            return false;
        }
        if rec.has_tla {
            return false;
        }
        for (dep, _) in &rec.dependencies {
            if !self.ready_for_sync_execution(dep, seen) {
                return false;
            }
        }
        true
    }

    pub(super) fn ensure_deferred_evaluated(&mut self, key: &str) -> Result<(), ScriptError> {
        let Some(rec) = self.modules.cyclic.get(key) else {
            return Ok(());
        };
        if self.is_module_scc_evaluated(key) {
            let root_key = rec.cycle_root.as_deref().unwrap_or(key);
            if let Some(error) = self
                .modules
                .cyclic
                .get(root_key)
                .and_then(|r| r.evaluation_error.clone())
                .or_else(|| self.modules.cyclic[key].evaluation_error.clone())
            {
                return Err(self.throw_value(error));
            }
            return Ok(());
        }
        if !self.ready_for_sync_execution(key, &mut HashSet::default()) {
            return Err(self.type_error(
                "Cannot synchronously evaluate an async or currently-evaluating module",
            ));
        }
        let cap = self.evaluate_cyclic_module(key);
        cap.borrow_mut().handled = true;
        if let PromiseOutcome::Rejected(reason) = cap.borrow().outcome.clone() {
            return Err(self.throw_value(reason));
        }
        Ok(())
    }

    // sends for the module an import() names, unless the page has it
    pub(super) fn read_import_ahead(&mut self, pending: &PendingDynamicImport) -> Option<u64> {
        if self.is_extension() || !self.web_mode || pending.type_attribute.is_some() {
            return None;
        }
        let base = pending.base_url.as_ref()?;
        let mapped = self.import_map.resolve(&pending.specifier, base);
        let target = mapped.as_deref().unwrap_or(&pending.specifier);
        let url = base.resolve(target).ok().filter(AppUrl::is_web)?;
        let key = url.to_string();
        let policies = self.content_security_policy();
        let check = policies.url(Directive::ScriptElem, &key, Initiator::default());
        if self.modules.cache.contains_key(&key) || check.is_err() {
            return None;
        }
        crate::navigation::read_element_ahead(
            self.resource_provider.as_deref(),
            self.cors_page().as_deref(),
            &url,
            &cors::ElementLoad::default().module().imported_by(base),
            ResourceDestination::Script,
        )
    }

    pub(super) fn run_pending_dynamic_import(
        &mut self,
        pending: &PendingDynamicImport,
    ) -> Result<Value, ScriptError> {
        let outcome = (|| -> Result<(ModuleNamespace, Vec<PromiseHandle>), ScriptError> {
            if self.is_extension() {
                return Err(runtime_error(
                    "Dynamic import is unavailable in extension scripts",
                ));
            }
            let Some(base_url) = pending.base_url.clone() else {
                return Err(runtime_error("dynamic import requires a document URL"));
            };
            if pending.source_phase
                && pending.specifier == "<module source>"
                && let Some(src_obj) = self.test262_module_source.clone()
            {
                let mut ns = ModuleNamespace::with_key("source:<module source>", BTreeMap::new());
                ns.module_source = Some(Value::Object(src_obj));
                return Ok((ns, Vec::new()));
            }
            let specifier_val = Value::String(pending.specifier.clone().into());
            let normalized = pending.type_attribute.clone().map(|kind| {
                let with_obj = self.object_from_entries(vec![("type".to_string(), kind)]);
                self.object_from_entries(vec![("with".to_string(), with_obj)])
            });
            let (namespace, eval_promises) = self.dynamic_import_async(
                base_url,
                &specifier_val,
                normalized.as_ref(),
                pending.defer_phase,
            )?;
            if pending.source_phase {
                return Err(self.throw_error(
                    "SyntaxError",
                    "source text modules do not have a source phase representation",
                ));
            }
            Ok((namespace, eval_promises))
        })();
        match outcome {
            Err(error) => {
                let reason = self.take_thrown(error);
                self.settle_promise(&pending.result, PromiseOutcome::Rejected(reason));
            }
            Ok((namespace, eval_promises)) => {
                if pending.source_phase
                    && let Some(src_val) = namespace.module_source.clone()
                {
                    self.settle_promise(&pending.result, PromiseOutcome::Fulfilled(src_val));
                    return Ok(Value::Undefined);
                }
                let mut waiting = Vec::new();
                for promise in eval_promises {
                    let outcome = promise.borrow().outcome.clone();
                    match outcome {
                        PromiseOutcome::Fulfilled(_) => {}
                        PromiseOutcome::Rejected(reason) => {
                            promise.borrow_mut().handled = true;
                            self.settle_promise(&pending.result, PromiseOutcome::Rejected(reason));
                            return Ok(Value::Undefined);
                        }
                        PromiseOutcome::Pending => waiting.push(promise),
                    }
                }
                if waiting.is_empty() {
                    let ns_val = if pending.defer_phase {
                        self.deferred_namespace_object(&namespace)
                    } else {
                        self.namespace_object(&namespace)
                    };
                    self.settle_promise(&pending.result, PromiseOutcome::Fulfilled(ns_val));
                } else {
                    let wait = Rc::new(DynamicImportWait {
                        remaining: Cell::new(waiting.len()),
                        settled: Cell::new(false),
                        namespace,
                        defer_phase: pending.defer_phase,
                        result: pending.result.clone(),
                    });
                    for promise in waiting {
                        let on_ok = self.native_function(
                            Native::Promise(Rc::new(
                                promises::PromiseFunction::DynamicImportFinish(wait.clone(), false),
                            )),
                            "",
                            1,
                        );
                        let on_err = self.native_function(
                            Native::Promise(Rc::new(
                                promises::PromiseFunction::DynamicImportFinish(wait.clone(), true),
                            )),
                            "",
                            1,
                        );
                        let derived = self.promise_then(promise, Some(&on_ok), Some(&on_err))?;
                        if let Value::Promise(p) = derived {
                            p.borrow_mut().handled = true;
                        }
                    }
                }
            }
        }
        Ok(Value::Undefined)
    }

    pub(super) fn finish_dynamic_import_wait(
        &mut self,
        wait: &DynamicImportWait,
        rejected: bool,
        reason: Value,
    ) -> Result<Value, ScriptError> {
        if wait.settled.get() {
            return Ok(Value::Undefined);
        }
        if rejected {
            wait.settled.set(true);
            self.settle_promise(&wait.result, PromiseOutcome::Rejected(reason));
            return Ok(Value::Undefined);
        }
        let left = wait.remaining.get().saturating_sub(1);
        wait.remaining.set(left);
        if left == 0 {
            wait.settled.set(true);
            let ns_val = if wait.defer_phase {
                self.deferred_namespace_object(&wait.namespace)
            } else {
                self.namespace_object(&wait.namespace)
            };
            self.settle_promise(&wait.result, PromiseOutcome::Fulfilled(ns_val));
        }
        Ok(Value::Undefined)
    }

    // the content of a module whose address holds it, a data: or blob: one, for what imports it
    pub(super) fn held_module(
        &mut self,
        address: &str,
        kind: &ast::ImportKind,
    ) -> Result<Vec<u8>, ScriptError> {
        let scheme = address[..5].to_ascii_lowercase();
        let policies = self.content_security_policy();
        let check = policies.url(Directive::ScriptElem, address, Initiator::default());
        let permitted = self.permits(check);
        self.report_refusals();
        if !permitted {
            return Err(runtime_error(format!(
                "a {scheme} module was refused by the content security policy"
            )));
        }
        let resource = Resource::held_in(address)
            .or_else(|| {
                let (mime_type, body) = self.object_url(address)?;
                Some(Resource::new(mime_type, body))
            })
            .ok_or_else(|| runtime_error(format!("module {address} was not found")))?;
        let fits = match kind {
            ast::ImportKind::Script => is_javascript(&resource),
            ast::ImportKind::Json => is_json(&resource),
            ast::ImportKind::Unsupported(_) => false,
            _ => true,
        };
        if !fits {
            return Err(runtime_error(format!(
                "a {scheme} module has unsupported MIME type {}",
                resource.mime_type()
            )));
        }
        Ok(resource.into_parts().1)
    }

    pub(super) fn synthetic_module(
        &mut self,
        bytes: Vec<u8>,
        kind: &ast::ImportKind,
    ) -> Result<BTreeMap<String, Value>, ScriptError> {
        let value = match kind {
            ast::ImportKind::Json => self.parse_json(&utf8_text(bytes))?,
            ast::ImportKind::Text => Value::String(utf8_text(bytes).into()),
            ast::ImportKind::Bytes => {
                let length = bytes.len();
                let buffer = Rc::new(RefCell::new(ByteBuffer::from(bytes)));
                self.set_buffer_flag(&buffer, realm::BUFFER_FLAG_IMMUTABLE);
                typed::new_typed(typed::ElementKind::Uint8, buffer, 0, length)
            }
            ast::ImportKind::Script | ast::ImportKind::Unsupported(_) => {
                return Err(runtime_error("unexpected synthetic module kind"));
            }
        };
        Ok(BTreeMap::from([("default".to_string(), value)]))
    }

    fn instantiate_synthetic(
        &mut self,
        graph: &mut ModuleGraph,
        bytes: Vec<u8>,
        url: AppUrl,
        kind: &ast::ImportKind,
        key: String,
    ) -> Result<(), ScriptError> {
        let locals = self.synthetic_module(bytes, kind)?;
        graph.order.push(key.clone());
        graph.records.insert(
            key,
            ModuleRecord {
                url,
                module: None,
                scope: None,
                locals,
                dependencies: Vec::new(),
                evaluated: true,
                module_source: None,
            },
        );
        Ok(())
    }

    fn instantiate<L: ModuleSourceLoader>(
        &mut self,
        graph: &mut ModuleGraph,
        mut module: ModuleCode,
        url: AppUrl,
        key: String,
        loader: &mut L,
    ) -> Result<(), ScriptError> {
        module.code.set_url(&Rc::new(url.clone()));
        self.register_script(&module.code, &key, true);
        let scope = vm::Scope::new(module.code.layout.clone(), None);
        // an import exported again is resolved through the module it came from, since this
        // module's slot only receives that binding once it links; deferred namespaces keep
        // their local binding cell so re-exporting them does not trigger eager evaluation
        let mut exports = Vec::new();
        for (exported, slot) in std::mem::take(&mut module.exports) {
            let imported =
                module
                    .imports
                    .iter()
                    .find_map(|(specifier, kind, deferred, bindings)| {
                        bindings
                            .iter()
                            .find(|(_, imported_slot)| *imported_slot == slot)
                            .map(|(binding, _)| {
                                (specifier.clone(), kind.clone(), *deferred, binding.clone())
                            })
                    });
            match imported {
                Some((from, kind, _, ast::ImportBinding::Named { imported, .. })) => {
                    module.reexports.push((from, kind, imported, exported))
                }
                Some((from, kind, false, ast::ImportBinding::Namespace(_))) => {
                    module.namespace_exports.push((from, kind, exported))
                }
                Some((from, kind, _, ast::ImportBinding::Source(_))) => {
                    module.source_exports.push((from, kind, exported))
                }
                _ => exports.push((exported, slot)),
            }
        }
        module.exports = exports;
        {
            let mut borrowed = scope.borrow_mut();
            for &slot in &module.lexical_slots {
                borrowed.slots[slot as usize] = Value::Uninitialized;
            }
        }
        let mut locals = BTreeMap::new();
        for (exported, slot) in &module.exports {
            let cell = {
                let mut borrowed = scope.borrow_mut();
                match &borrowed.slots[*slot as usize] {
                    Value::Binding(existing) => existing.clone(),
                    initial => {
                        let cell = Rc::new(RefCell::new(initial.clone()));
                        borrowed.slots[*slot as usize] = Value::Binding(cell.clone());
                        cell
                    }
                }
            };
            locals.insert(exported.to_string(), Value::ConstBinding(cell));
        }
        let requested = module.requested.clone();
        graph.order.push(key.clone());
        graph.records.insert(
            key.clone(),
            ModuleRecord {
                url: url.clone(),
                module: Some(module),
                scope: Some(scope),
                locals,
                dependencies: Vec::new(),
                evaluated: false,
                module_source: None,
            },
        );
        if graph.fetched.is_none() {
            for (specifier, kind, _) in &requested {
                if *kind != ast::ImportKind::Script {
                    continue;
                }
                let mapped = self.import_map.resolve(specifier, &url);
                let target = mapped.as_deref().unwrap_or(specifier);
                let Ok(asked) = url.resolve(target) else {
                    continue;
                };
                let request = asked.to_string();
                if !graph.records.contains_key(&request)
                    && !self.modules.cache.contains_key(&request)
                    && !graph.pending_scripts.contains_key(&request)
                    && loader.read_ahead(&url, target).is_some()
                {
                    graph
                        .pending_scripts
                        .insert(request, (url.clone(), target.to_owned()));
                }
            }
        }
        for (specifier, kind, deferred) in requested {
            if &*specifier == "<module source>"
                && let Some(src_obj) = self.test262_module_source.clone()
            {
                let dependency = "source:<module source>".to_string();
                if let Some(record) = graph.records.get_mut(&key) {
                    record.dependencies.push((
                        specifier.to_string(),
                        kind.clone(),
                        deferred,
                        dependency.clone(),
                    ));
                }
                if !graph.records.contains_key(&dependency)
                    && !self.modules.cache.contains_key(&dependency)
                {
                    graph.order.push(dependency.clone());
                    graph.records.insert(
                        dependency,
                        ModuleRecord {
                            url: url.clone(),
                            module: None,
                            scope: None,
                            locals: BTreeMap::new(),
                            dependencies: Vec::new(),
                            evaluated: true,
                            module_source: Some(Value::Object(src_obj)),
                        },
                    );
                }
                continue;
            }
            let mapped = self.import_map.resolve(&specifier, &url);
            let target_ref = mapped.as_deref().unwrap_or(&specifier);
            let held = content_address(target_ref);
            let candidate_url = url.resolve(target_ref).ok();
            let known = match &held {
                Some(address) => Some(module_cache_key(address, &kind)),
                None => candidate_url
                    .as_ref()
                    .map(|requested| module_cache_key(requested, &kind)),
            };
            let dependency = if let Some(dep) = &known
                && (graph.records.contains_key(dep) || self.modules.cache.contains_key(dep))
            {
                dep.clone()
            } else if let Some((address, dep)) = held.zip(known.clone()) {
                let bytes = self.held_module(&address, &kind)?;
                let url = url.clone();
                match kind {
                    ast::ImportKind::Script => {
                        let module = compiler::compile_module_cached(&utf8_text(bytes))?;
                        self.instantiate(graph, module, url, dep.clone(), loader)?;
                    }
                    _ => self.instantiate_synthetic(graph, bytes, url, &kind, dep.clone())?,
                }
                dep
            } else if kind == ast::ImportKind::Script
                && let Some(dep) = known
                && let Some((url, module)) =
                    graph.fetched.as_mut().and_then(|ready| ready.remove(&dep))
            {
                self.instantiate(graph, module, url, dep.clone(), loader)?;
                dep
            } else {
                let pending = candidate_url
                    .as_ref()
                    .filter(|_| kind == ast::ImportKind::Script)
                    .and_then(|asked| graph.pending_scripts.remove(&asked.to_string()));
                let (referrer, reference) = pending
                    .as_ref()
                    .map_or((&url, target_ref), |(from, target)| (from, target.as_str()));
                let (dependency_url, bytes) =
                    loader.load_module_bytes(referrer, reference, &kind)?;
                // a json, text or bytes import would hand a local page any file it can name
                if dependency_url.is_local() && kind != ast::ImportKind::Script {
                    return Err(runtime_error("a local page cannot import a file as data"));
                }
                let dep =
                    module_cache_key(candidate_url.as_ref().unwrap_or(&dependency_url), &kind);
                if !graph.records.contains_key(&dep) && !self.modules.cache.contains_key(&dep) {
                    if matches!(kind, ast::ImportKind::Script) {
                        self.instantiate(
                            graph,
                            compiler::compile_module_cached(&utf8_text(bytes))?,
                            dependency_url,
                            dep.clone(),
                            loader,
                        )?;
                    } else {
                        self.instantiate_synthetic(
                            graph,
                            bytes,
                            dependency_url,
                            &kind,
                            dep.clone(),
                        )?;
                    }
                }
                dep
            };
            if let Some(record) = graph.records.get_mut(&key) {
                record.dependencies.push((
                    specifier.to_string(),
                    kind.clone(),
                    deferred,
                    dependency,
                ));
            }
        }
        Ok(())
    }

    // the binding a module exports under a name, following re-exports and star exports
    fn resolve_export(
        &self,
        graph: &ModuleGraph,
        key: &str,
        name: &str,
        visiting: &mut Vec<(String, String)>,
    ) -> ExportResolution {
        if let Some(namespace) = self.modules.cache.get(key) {
            return match namespace.values.get(name) {
                Some(value) => ExportResolution::Found(value.clone()),
                None => ExportResolution::NotFound,
            };
        }
        let visit = (key.to_string(), name.to_string());
        if visiting.contains(&visit) {
            return ExportResolution::NotFound;
        }
        visiting.push(visit);
        let Some(record) = graph.records.get(key) else {
            return ExportResolution::NotFound;
        };
        if let Some(local) = record.locals.get(name) {
            return ExportResolution::Found(local.clone());
        }
        let Some(module) = record.module.as_ref() else {
            return ExportResolution::NotFound;
        };
        for (from, kind, imported, exported) in &module.reexports {
            if &**exported == name {
                let Some(source) = record.dependency(from, kind) else {
                    return ExportResolution::NotFound;
                };
                return self.resolve_export(graph, source, imported, visiting);
            }
        }
        for (from, kind, alias) in &module.namespace_exports {
            if &**alias == name {
                let Some(source) = record.dependency(from, kind) else {
                    return ExportResolution::NotFound;
                };
                if let Some(cached) = self
                    .modules
                    .cache
                    .get(source)
                    .or_else(|| graph.namespaces.get(source))
                {
                    return ExportResolution::Found(self.namespace_object(cached));
                }
                return ExportResolution::NotFound;
            }
        }
        for (from, kind, alias) in &module.source_exports {
            if &**alias == name {
                let Some(source) = record.dependency(from, kind) else {
                    return ExportResolution::NotFound;
                };
                if let Some(src_val) = graph
                    .records
                    .get(source)
                    .and_then(|r| r.module_source.clone())
                    .or_else(|| {
                        self.modules
                            .cache
                            .get(source)
                            .and_then(|ns| ns.module_source.clone())
                    })
                {
                    return ExportResolution::Found(src_val);
                }
                return ExportResolution::NotFound;
            }
        }
        if name == "default" {
            return ExportResolution::NotFound;
        }
        let mut found: Option<Value> = None;
        for (from, kind) in &module.star_exports {
            let Some(source) = record.dependency(from, kind) else {
                continue;
            };
            match self.resolve_export(graph, source, name, visiting) {
                ExportResolution::Ambiguous => return ExportResolution::Ambiguous,
                ExportResolution::NotFound => {}
                ExportResolution::Found(value) => {
                    if let Some(existing) = &found {
                        if !same_export_binding(existing, &value) {
                            return ExportResolution::Ambiguous;
                        }
                    } else {
                        found = Some(value);
                    }
                }
            }
        }
        match found {
            Some(value) => ExportResolution::Found(value),
            None => ExportResolution::NotFound,
        }
    }

    // every name a module exports, with its binding
    fn module_exports(
        &self,
        graph: &ModuleGraph,
        key: &str,
        visiting: &mut Vec<(String, String)>,
    ) -> Result<BTreeMap<String, Value>, ScriptError> {
        if let Some(namespace) = self.modules.cache.get(key) {
            return Ok(namespace.values.clone());
        }
        let Some(record) = graph.records.get(key) else {
            return Ok(BTreeMap::new());
        };
        let mut names = record.locals.keys().cloned().collect::<Vec<_>>();
        if let Some(module) = record.module.as_ref() {
            names.extend(
                module
                    .reexports
                    .iter()
                    .map(|(_, _, _, exported)| exported.to_string()),
            );
            names.extend(
                module
                    .namespace_exports
                    .iter()
                    .map(|(_, _, alias)| alias.to_string()),
            );
            names.extend(
                module
                    .source_exports
                    .iter()
                    .map(|(_, _, alias)| alias.to_string()),
            );
            let marker = (key.to_string(), "*".to_string());
            if !visiting.contains(&marker) {
                visiting.push(marker);
                for (from, kind) in &module.star_exports {
                    if let Some(source) = record.dependency(from, kind) {
                        let starred = self.module_exports(graph, source, visiting)?;
                        names.extend(starred.into_keys().filter(|name| name != "default"));
                    }
                }
            }
        }
        let mut values = BTreeMap::new();
        for name in names {
            if values.contains_key(&name) {
                continue;
            }
            if let ExportResolution::Found(value) =
                self.resolve_export(graph, key, &name, &mut Vec::new())
            {
                values.insert(name, value);
            }
        }
        Ok(values)
    }

    // fills every import slot from the bindings the graph exports
    fn link(&mut self, graph: &mut ModuleGraph) -> Result<(), ScriptError> {
        // pre-allocate namespace shells so circular namespace re-exports resolve without recursing
        for key in &graph.order {
            graph
                .namespaces
                .insert(key.clone(), self.namespace_shell(key));
        }
        // verify indirect re-exports resolve unambiguously and non-circularly
        for key in graph.order.clone() {
            let reexports = {
                let record = &graph.records[&key];
                let Some(module) = record.module.as_ref() else {
                    continue;
                };
                module
                    .reexports
                    .iter()
                    .map(|(from, kind, imported, exported)| {
                        let source = record
                            .dependency(from, kind)
                            .expect("every requested module was instantiated")
                            .to_string();
                        (from.clone(), imported.clone(), exported.clone(), source)
                    })
                    .collect::<Vec<_>>()
            };
            for (from, imported, exported, source) in reexports {
                let mut visiting = vec![(key.clone(), exported.to_string())];
                match self.resolve_export(graph, &source, &imported, &mut visiting) {
                    ExportResolution::Found(_) => {}
                    ExportResolution::Ambiguous => {
                        return Err(self.throw_error(
                            "SyntaxError",
                            format!("ambiguous export {imported} from {from}"),
                        ));
                    }
                    ExportResolution::NotFound => {
                        return Err(self.throw_error(
                            "SyntaxError",
                            format!("module {from} has no export {imported}"),
                        ));
                    }
                }
            }
        }
        // populate shared namespace records before binding namespace imports
        for key in graph.order.clone() {
            let values = self.module_exports(graph, &key, &mut Vec::new())?;
            if let Some(ns) = graph.namespaces.get_mut(&key) {
                self.populate_namespace_object(ns, values);
            }
        }
        for key in graph.order.clone() {
            let mut slots = Vec::new();
            {
                let record = &graph.records[&key];
                let Some(module) = record.module.as_ref() else {
                    continue;
                };
                for (specifier, kind, deferred, bindings) in &module.imports {
                    let source = record
                        .dependency(specifier, kind)
                        .expect("every requested module was instantiated")
                        .to_string();
                    for (binding, slot) in bindings {
                        let value = match binding {
                            ast::ImportBinding::Named { imported, .. } => {
                                match self.resolve_export(graph, &source, imported, &mut Vec::new())
                                {
                                    ExportResolution::Found(value) => value,
                                    ExportResolution::Ambiguous => {
                                        return Err(self.throw_error(
                                            "SyntaxError",
                                            format!("ambiguous export {imported} from {specifier}"),
                                        ));
                                    }
                                    ExportResolution::NotFound => {
                                        return Err(self.throw_error(
                                            "SyntaxError",
                                            format!("module {specifier} has no export {imported}"),
                                        ));
                                    }
                                }
                            }
                            ast::ImportBinding::Namespace(_) => {
                                if let Some(cached) = self
                                    .modules
                                    .cache
                                    .get(&source)
                                    .or_else(|| graph.namespaces.get(&source))
                                {
                                    if *deferred {
                                        self.deferred_namespace_object(cached)
                                    } else {
                                        self.namespace_object(cached)
                                    }
                                } else {
                                    let values =
                                        self.module_exports(graph, &source, &mut Vec::new())?;
                                    let ns = ModuleNamespace::with_key(source.as_str(), values);
                                    if *deferred {
                                        self.deferred_namespace_object(&ns)
                                    } else {
                                        self.namespace_object(&ns)
                                    }
                                }
                            }
                            ast::ImportBinding::Source(_) => {
                                match graph
                                    .records
                                    .get(&source)
                                    .and_then(|r| r.module_source.clone())
                                    .or_else(|| {
                                        self.modules
                                            .cache
                                            .get(&source)
                                            .and_then(|ns| ns.module_source.clone())
                                    }) {
                                    Some(src_val) => src_val,
                                    None => {
                                        return Err(self.throw_error(
                                            "SyntaxError",
                                            "source text modules do not have a source phase representation",
                                        ));
                                    }
                                }
                            }
                        };
                        let value = match value {
                            Value::Binding(cell) | Value::ConstBinding(cell) => {
                                Value::ConstBinding(cell)
                            }
                            value => value,
                        };
                        slots.push((*slot, value));
                    }
                }
            }
            if let Some(scope_ref) = graph.records[&key].scope.as_ref() {
                let mut scope = scope_ref.borrow_mut();
                for (slot, value) in slots {
                    match &scope.slots[slot as usize] {
                        Value::Binding(cell) | Value::ConstBinding(cell) => {
                            *cell.borrow_mut() = value;
                        }
                        _ => scope.slots[slot as usize] = value,
                    }
                }
            }
        }
        // instantiate hoisted module function declarations before any module body evaluates
        for key in graph.order.clone() {
            let (hoisted, scope) = {
                let record = &graph.records[&key];
                let (Some(module), Some(scope)) = (record.module.as_ref(), record.scope.as_ref())
                else {
                    continue;
                };
                let hoisted: Vec<(u16, Rc<compiler::Code>)> = module
                    .hoisted_functions
                    .iter()
                    .map(|&(slot, child)| (slot, module.code.children[child as usize].clone()))
                    .collect();
                (hoisted, scope.clone())
            };
            for (slot, child) in hoisted {
                let closure = self.new_closure(child, Some(scope.clone()));
                let mut borrowed = scope.borrow_mut();
                match &borrowed.slots[slot as usize] {
                    Value::Binding(cell) | Value::ConstBinding(cell) => {
                        *cell.borrow_mut() = closure;
                    }
                    _ => borrowed.slots[slot as usize] = closure,
                }
            }
        }
        Ok(())
    }
}
