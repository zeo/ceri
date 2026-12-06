// ES module graphs in the standard's three steps: every module in the graph is instantiated
// with its export bindings first, imports and re-exports are then resolved against those
// bindings (so import cycles link), and modules run after their dependencies

use super::compiler::ModuleCode;
use super::*;

pub(super) struct DeferredModule {
    pub(super) url: AppUrl,
    pub(super) code: Rc<compiler::Code>,
    pub(super) scope: vm::ScopeRef,
    pub(super) dependencies: Vec<(String, bool)>,
    pub(super) has_tla: bool,
    pub(super) pending_promise: Option<PromiseHandle>,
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
}

impl ModuleRecord {
    fn dependency(&self, specifier: &str, kind: &ast::ImportKind) -> Option<&str> {
        self.dependencies
            .iter()
            .find(|(requested, k, _, _)| requested == specifier && k == kind)
            .map(|(_, _, _, key)| key.as_str())
    }
}

fn module_cache_key(url: &AppUrl, kind: &ast::ImportKind) -> String {
    match kind {
        ast::ImportKind::Script => url.to_string(),
        ast::ImportKind::Json => format!("json:{url}"),
        ast::ImportKind::Text => format!("text:{url}"),
        ast::ImportKind::Bytes => format!("bytes:{url}"),
        ast::ImportKind::Unsupported(other) => format!("{other}:{url}"),
    }
}

#[derive(Default)]
pub(super) struct ModuleGraph {
    records: HashMap<String, ModuleRecord>,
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

type ModuleDepEdges = HashMap<String, Vec<String>>;

impl ScriptRuntime {
    pub(super) fn execute_module_graph<L: ModuleSourceLoader>(
        &mut self,
        source: &str,
        url: AppUrl,
        loader: &mut L,
    ) -> Result<ModuleNamespace, ScriptError> {
        self.execute_module_graph_with_phase(source, url, loader, false)
    }

    pub(super) fn execute_module_graph_with_phase<L: ModuleSourceLoader>(
        &mut self,
        source: &str,
        url: AppUrl,
        loader: &mut L,
        defer_phase: bool,
    ) -> Result<ModuleNamespace, ScriptError> {
        let key = url.to_string();
        if let Some(error_value) = self.module_errors.get(&key).cloned() {
            return Err(self.throw_value(error_value));
        }
        if self.module_cache.contains_key(&key) {
            if self.deferred_modules.contains_key(&key) {
                let mut stack = Vec::new();
                let mut pending = Vec::new();
                let res = if defer_phase {
                    self.evaluate_async_transitive(&key, &mut stack, &mut pending)
                } else {
                    self.evaluate_stored(&key, &mut stack, &mut pending)
                };
                self.finish_graph_evaluation(res, &mut pending, &stack, None)?;
            }
            return Ok(self.module_cache[&key].clone());
        }
        let mut graph = ModuleGraph::default();
        self.instantiate(&mut graph, source, url, loader)?;
        self.link(&mut graph)?;
        let keys = graph.order.clone();
        for current in &keys {
            let namespace = graph
                .namespaces
                .remove(current)
                .unwrap_or_else(|| ModuleNamespace::with_key(current.as_str(), BTreeMap::new()));
            self.module_cache.insert(current.clone(), namespace);
        }
        let dep_edges: HashMap<String, Vec<String>> = graph
            .records
            .iter()
            .map(|(k, r)| {
                (
                    k.clone(),
                    r.dependencies
                        .iter()
                        .map(|(_, _, _, d)| d.clone())
                        .collect(),
                )
            })
            .collect();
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
                self.deferred_modules.insert(
                    current.clone(),
                    DeferredModule {
                        url: record.url,
                        code: module.code,
                        scope,
                        dependencies: deps,
                        has_tla: module.has_tla,
                        pending_promise: None,
                    },
                );
            }
        }
        let mut stack = Vec::new();
        let mut pending = Vec::new();
        let eval_result = if defer_phase {
            self.evaluate_async_transitive(&key, &mut stack, &mut pending)
        } else {
            self.evaluate_stored(&key, &mut stack, &mut pending)
        };
        self.finish_graph_evaluation(eval_result, &mut pending, &stack, Some((&keys, &dep_edges)))?;
        Ok(self.module_cache[&key].clone())
    }

    fn finish_graph_evaluation(
        &mut self,
        eval_result: Result<(), (String, ScriptError)>,
        pending: &mut Vec<(String, PromiseHandle)>,
        stack: &[String],
        graph_info: Option<(&[String], &ModuleDepEdges)>,
    ) -> Result<(), ScriptError> {
        let final_result = match eval_result {
            Ok(()) => self.await_pending_modules(pending),
            Err(err) => Err(err),
        };
        if let Err((failing, error)) = final_result {
            for (k, _) in pending.drain(..) {
                self.evaluating_modules.remove(&k);
            }
            for k in stack {
                self.evaluating_modules.remove(k);
            }
            self.evaluating_modules.remove(&failing);
            let thrown = self.take_thrown(error);
            let mut failed = HashSet::default();
            failed.insert(failing.clone());
            for ancestor in stack {
                failed.insert(ancestor.clone());
            }
            if let Some((keys, dep_edges)) = graph_info {
                for current in keys {
                    if !failed.contains(current)
                        && !self.deferred_modules.contains_key(current)
                        && edges_reach(dep_edges, current, &failing)
                    {
                        failed.insert(current.clone());
                    }
                }
                for current in keys {
                    if failed.contains(current) {
                        self.module_cache.remove(current);
                        self.deferred_modules.remove(current);
                        self.module_errors.insert(current.clone(), thrown.clone());
                    }
                }
            } else {
                for current in &failed {
                    self.module_cache.remove(current);
                    self.deferred_modules.remove(current);
                    self.module_errors.insert(current.clone(), thrown.clone());
                }
            }
            return Err(self.throw_value(thrown));
        }
        Ok(())
    }

    fn await_pending_modules(
        &mut self,
        pending: &mut Vec<(String, PromiseHandle)>,
    ) -> Result<(), (String, ScriptError)> {
        if pending.is_empty() {
            return Ok(());
        }
        let items = std::mem::take(pending);
        let root_base = self.temp_roots.len();
        for (_, promise) in &items {
            self.temp_roots.push(Value::Promise(promise.clone()));
        }
        let drained = self.drain_microtasks();
        self.temp_roots.truncate(root_base);
        if let Err(err) = drained {
            for (k, _) in &items {
                self.evaluating_modules.remove(k);
                self.deferred_modules.remove(k);
            }
            return Err((items[0].0.clone(), err));
        }
        let mut first_error: Option<(String, Value)> = None;
        for (k, promise) in items {
            let outcome = {
                let mut data = promise.borrow_mut();
                match data.outcome.clone() {
                    PromiseOutcome::Rejected(reason) => {
                        data.handled = true;
                        Some(Err(reason))
                    }
                    PromiseOutcome::Fulfilled(_) => Some(Ok(())),
                    PromiseOutcome::Pending => None,
                }
            };
            match outcome {
                Some(Ok(())) => {
                    self.evaluating_modules.remove(&k);
                    self.deferred_modules.remove(&k);
                }
                Some(Err(reason)) => {
                    self.evaluating_modules.remove(&k);
                    self.deferred_modules.remove(&k);
                    if first_error.is_none() {
                        first_error = Some((k, reason));
                    }
                }
                None => {
                    // stays in evaluating_modules and deferred_modules until its promise settles
                    if let Some(rec) = self.deferred_modules.get_mut(&k) {
                        rec.pending_promise = Some(promise);
                    }
                }
            }
        }
        if let Some((failing, reason)) = first_error {
            return Err((failing, self.throw_value(reason)));
        }
        Ok(())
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
        if self.evaluating_modules.contains(key) {
            return;
        }
        let Some(rec) = self.deferred_modules.get(key) else {
            return;
        };
        if rec.has_tla {
            if !out.contains(&key.to_string()) {
                out.push(key.to_string());
            }
            return;
        }
        for (dep, _) in &rec.dependencies {
            self.gather_async_transitive(dep, seen, out);
        }
    }

    fn evaluate_async_transitive(
        &mut self,
        key: &str,
        stack: &mut Vec<String>,
        pending: &mut Vec<(String, PromiseHandle)>,
    ) -> Result<(), (String, ScriptError)> {
        let mut async_deps = Vec::new();
        self.gather_async_transitive(key, &mut HashSet::default(), &mut async_deps);
        for dep in async_deps {
            self.evaluate_stored(&dep, stack, pending)?;
        }
        Ok(())
    }

    fn evaluate_stored(
        &mut self,
        key: &str,
        stack: &mut Vec<String>,
        pending: &mut Vec<(String, PromiseHandle)>,
    ) -> Result<(), (String, ScriptError)> {
        if let Some(error_value) = self.module_errors.get(key).cloned() {
            return Err((key.to_string(), self.throw_value(error_value)));
        }
        if !self.deferred_modules.contains_key(key) || self.evaluating_modules.contains(key) {
            return Ok(());
        }
        self.evaluating_modules.insert(key.to_string());
        stack.push(key.to_string());
        let dependencies = self.deferred_modules[key].dependencies.clone();
        let mut dep_pending = Vec::new();
        for (dep_key, is_deferred) in dependencies {
            let res = if is_deferred {
                self.evaluate_async_transitive(&dep_key, stack, &mut dep_pending)
            } else {
                self.evaluate_stored(&dep_key, stack, &mut dep_pending)
            };
            if let Err(err) = res {
                for (k, _) in dep_pending {
                    self.evaluating_modules.remove(&k);
                }
                self.evaluating_modules.remove(key);
                stack.pop();
                return Err(err);
            }
        }
        if !dep_pending.is_empty()
            && let Err(err) = self.await_pending_modules(&mut dep_pending)
        {
            self.evaluating_modules.remove(key);
            stack.pop();
            return Err(err);
        }
        let Some((code, scope, url)) = self
            .deferred_modules
            .get(key)
            .map(|r| (r.code.clone(), r.scope.clone(), r.url.clone()))
        else {
            self.evaluating_modules.remove(key);
            stack.pop();
            return Ok(());
        };
        match self.run_module_code_step(code, scope, url) {
            Ok(None) => {
                self.evaluating_modules.remove(key);
                self.deferred_modules.remove(key);
                stack.pop();
                Ok(())
            }
            Ok(Some(promise)) => {
                if let Some(rec) = self.deferred_modules.get_mut(key) {
                    rec.pending_promise = Some(promise.clone());
                }
                pending.push((key.to_string(), promise));
                stack.pop();
                Ok(())
            }
            Err(error) => {
                self.evaluating_modules.remove(key);
                stack.pop();
                Err((key.to_string(), error))
            }
        }
    }

    fn ready_for_sync_execution(&self, key: &str, seen: &mut HashSet<String>) -> bool {
        if !seen.insert(key.to_string()) {
            return true;
        }
        if self.evaluating_modules.contains(key) {
            return false;
        }
        let Some(rec) = self.deferred_modules.get(key) else {
            return true;
        };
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

    fn sync_settled_async_modules(&mut self) {
        let keys: Vec<String> = self
            .deferred_modules
            .iter()
            .filter_map(|(k, r)| r.pending_promise.as_ref().map(|_| k.clone()))
            .collect();
        for key in keys {
            let outcome = self
                .deferred_modules
                .get(&key)
                .and_then(|r| r.pending_promise.as_ref())
                .and_then(|p| {
                    let mut data = p.borrow_mut();
                    match data.outcome.clone() {
                        PromiseOutcome::Fulfilled(_) => Some(Ok(())),
                        PromiseOutcome::Rejected(reason) => {
                            data.handled = true;
                            Some(Err(reason))
                        }
                        PromiseOutcome::Pending => None,
                    }
                });
            match outcome {
                Some(Ok(())) => {
                    self.evaluating_modules.remove(&key);
                    self.deferred_modules.remove(&key);
                }
                Some(Err(reason)) => {
                    self.evaluating_modules.remove(&key);
                    self.deferred_modules.remove(&key);
                    self.module_cache.remove(&key);
                    self.module_errors.insert(key, reason);
                }
                None => {}
            }
        }
    }

    pub(super) fn ensure_deferred_evaluated(&mut self, key: &str) -> Result<(), ScriptError> {
        self.sync_settled_async_modules();
        if let Some(error_value) = self.module_errors.get(key).cloned() {
            return Err(self.throw_value(error_value));
        }
        if !self.deferred_modules.contains_key(key) {
            if self.evaluating_modules.contains(key) {
                return Err(self.type_error(
                    "Cannot synchronously evaluate a module that is currently evaluating",
                ));
            }
            return Ok(());
        }
        if !self.ready_for_sync_execution(key, &mut HashSet::default()) {
            return Err(self.type_error(
                "Cannot synchronously evaluate an async or currently-evaluating module",
            ));
        }
        let mut stack = Vec::new();
        let mut pending = Vec::new();
        let res = self.evaluate_stored(key, &mut stack, &mut pending);
        self.finish_graph_evaluation(res, &mut pending, &stack, None)
    }

    fn instantiate_synthetic(
        &mut self,
        graph: &mut ModuleGraph,
        bytes: Vec<u8>,
        url: AppUrl,
        kind: &ast::ImportKind,
    ) -> Result<(), ScriptError> {
        let key = module_cache_key(&url, kind);
        let value = match kind {
            ast::ImportKind::Json => {
                let text = String::from_utf8(bytes)
                    .map_err(|_| runtime_error(format!("module {} is not UTF-8", url.path())))?;
                self.parse_json(&text)?
            }
            ast::ImportKind::Text => {
                let text = String::from_utf8(bytes)
                    .map_err(|_| runtime_error(format!("module {} is not UTF-8", url.path())))?;
                Value::String(text.into())
            }
            ast::ImportKind::Bytes => {
                let length = bytes.len();
                let buffer = Rc::new(RefCell::new(ByteBuffer {
                    bytes,
                    max: None,
                    detached: false,
                }));
                self.set_buffer_flag(&buffer, realm::BUFFER_FLAG_IMMUTABLE);
                typed::new_typed(typed::ElementKind::Uint8, buffer, 0, length)
            }
            ast::ImportKind::Script | ast::ImportKind::Unsupported(_) => {
                return Err(runtime_error("unexpected synthetic module kind"));
            }
        };
        let mut locals = BTreeMap::new();
        locals.insert("default".to_string(), value);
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
            },
        );
        Ok(())
    }

    fn instantiate<L: ModuleSourceLoader>(
        &mut self,
        graph: &mut ModuleGraph,
        source: &str,
        url: AppUrl,
        loader: &mut L,
    ) -> Result<(), ScriptError> {
        let key = url.to_string();
        let module = parser::parse_module(source)?;
        let mut module = compiler::Compiler::new(source).compile_module(&module)?;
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
            },
        );
        for (specifier, kind, deferred) in requested {
            let mapped = self.import_map.resolve(&specifier, &url);
            let target_ref = mapped.as_deref().unwrap_or(&specifier);
            let (dependency_url, bytes) = loader.load_module_bytes(&url, target_ref, &kind)?;
            let dependency = module_cache_key(&dependency_url, &kind);
            if let Some(record) = graph.records.get_mut(&key) {
                record.dependencies.push((
                    specifier.to_string(),
                    kind.clone(),
                    deferred,
                    dependency.clone(),
                ));
            }
            if !graph.records.contains_key(&dependency)
                && !self.module_cache.contains_key(&dependency)
            {
                if matches!(kind, ast::ImportKind::Script) {
                    let dependency_source = String::from_utf8(bytes).map_err(|_| {
                        runtime_error(format!("module {} is not UTF-8", dependency_url.path()))
                    })?;
                    self.instantiate(graph, &dependency_source, dependency_url, loader)?;
                } else {
                    self.instantiate_synthetic(graph, bytes, dependency_url, &kind)?;
                }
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
        if let Some(namespace) = self.module_cache.get(key) {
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
                    .module_cache
                    .get(source)
                    .or_else(|| graph.namespaces.get(source))
                {
                    return ExportResolution::Found(self.namespace_object(cached));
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
        if let Some(namespace) = self.module_cache.get(key) {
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
                                    .module_cache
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

fn edges_reach(edges: &HashMap<String, Vec<String>>, start: &str, target: &str) -> bool {
    let mut visited = HashSet::default();
    let mut work = vec![start];
    while let Some(current) = work.pop() {
        if !visited.insert(current) {
            continue;
        }
        let Some(deps) = edges.get(current) else {
            continue;
        };
        for dep in deps {
            if dep == target {
                return true;
            }
            work.push(dep.as_str());
        }
    }
    false
}
