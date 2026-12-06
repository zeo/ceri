// ES module graphs in the standard's three steps: every module in the graph is instantiated
// with its export bindings first, imports and re-exports are then resolved against those
// bindings (so import cycles link), and modules run after their dependencies

use super::compiler::ModuleCode;
use super::*;

struct ModuleRecord {
    url: AppUrl,
    module: ModuleCode,
    scope: vm::ScopeRef,
    // the module's own exports, as binding cells in its scope
    locals: BTreeMap<String, Value>,
    // each specifier this module requested, in source order, with the module it named
    dependencies: Vec<(String, String)>,
    evaluated: bool,
}

impl ModuleRecord {
    fn dependency(&self, specifier: &str) -> Option<&str> {
        self.dependencies
            .iter()
            .find(|(requested, _)| requested == specifier)
            .map(|(_, key)| key.as_str())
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

impl ScriptRuntime {
    pub(super) fn execute_module_graph<L: ModuleSourceLoader>(
        &mut self,
        source: &str,
        url: AppUrl,
        loader: &mut L,
    ) -> Result<ModuleNamespace, ScriptError> {
        let key = url.to_string();
        if let Some(error_value) = self.module_errors.get(&key).cloned() {
            return Err(self.throw_value(error_value));
        }
        if let Some(namespace) = self.module_cache.get(&key) {
            return Ok(namespace.clone());
        }
        let mut graph = ModuleGraph::default();
        self.instantiate(&mut graph, source, url, loader)?;
        self.link(&mut graph)?;
        let keys = graph.order.clone();
        for current in &keys {
            let namespace = graph
                .namespaces
                .remove(current)
                .unwrap_or_else(|| ModuleNamespace::new(BTreeMap::new()));
            self.module_cache.insert(current.clone(), namespace);
        }
        // keep every module scope in the graph rooted while evaluating modules
        let module_root_base = self.active_module_scopes.len();
        self.active_module_scopes
            .extend(graph.records.values().map(|record| record.scope.clone()));
        let mut stack = Vec::new();
        let eval_result = self.evaluate(&mut graph, &key, &mut stack);
        self.active_module_scopes.truncate(module_root_base);
        // record the evaluation error on the failing module, its cycle, and its ancestors
        if let Err((failing, error)) = eval_result {
            let thrown = self.take_thrown(error);
            let mut failed = HashSet::default();
            failed.insert(failing.clone());
            for ancestor in stack {
                failed.insert(ancestor);
            }
            // any evaluated module that can reach the failing module belongs to its cycle
            for current in &keys {
                if !failed.contains(current)
                    && graph.records.get(current).is_some_and(|r| r.evaluated)
                    && module_reaches(&graph, current, &failing)
                {
                    failed.insert(current.clone());
                }
            }
            for current in &keys {
                if failed.contains(current) {
                    self.module_cache.remove(current);
                    self.module_errors.insert(current.clone(), thrown.clone());
                } else if !graph.records.get(current).is_some_and(|r| r.evaluated) {
                    self.module_cache.remove(current);
                }
            }
            return Err(self.throw_value(thrown));
        }
        Ok(self.module_cache[&key].clone())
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
        // module's slot only receives that binding once it links
        let mut exports = Vec::new();
        for (exported, slot) in std::mem::take(&mut module.exports) {
            let imported = module.imports.iter().find_map(|(specifier, bindings)| {
                bindings
                    .iter()
                    .find(|(_, imported_slot)| *imported_slot == slot)
                    .map(|(binding, _)| (specifier.clone(), binding.clone()))
            });
            match imported {
                Some((from, ast::ImportBinding::Named { imported, .. })) => {
                    module.reexports.push((from, imported, exported))
                }
                Some((from, ast::ImportBinding::Namespace(_))) => {
                    module.namespace_exports.push((from, exported))
                }
                None => exports.push((exported, slot)),
            }
        }
        module.exports = exports;
        let mut locals = BTreeMap::new();
        for (exported, slot) in &module.exports {
            let cell = Rc::new(RefCell::new(Value::Undefined));
            scope.borrow_mut().slots[*slot as usize] = Value::Binding(cell.clone());
            locals.insert(exported.to_string(), Value::ConstBinding(cell));
        }
        let specifiers = module
            .imports
            .iter()
            .map(|(specifier, _)| specifier.clone())
            .chain(module.reexports.iter().map(|(from, _, _)| from.clone()))
            .chain(
                module
                    .namespace_exports
                    .iter()
                    .map(|(from, _)| from.clone()),
            )
            .chain(module.star_exports.iter().cloned())
            .collect::<Vec<_>>();
        graph.order.push(key.clone());
        graph.records.insert(
            key.clone(),
            ModuleRecord {
                url: url.clone(),
                module,
                scope,
                locals,
                dependencies: Vec::new(),
                evaluated: false,
            },
        );
        for specifier in specifiers {
            let mapped = self.import_map.resolve(&specifier, &url);
            let (dependency_url, dependency_source) =
                loader.load_module(&url, mapped.as_deref().unwrap_or(&specifier))?;
            let dependency = dependency_url.to_string();
            if let Some(record) = graph.records.get_mut(&key) {
                record
                    .dependencies
                    .push((specifier.to_string(), dependency.clone()));
            }
            if !graph.records.contains_key(&dependency)
                && !self.module_cache.contains_key(&dependency)
            {
                self.instantiate(graph, &dependency_source, dependency_url, loader)?;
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
        for (from, imported, exported) in &record.module.reexports {
            if &**exported == name {
                let Some(source) = record.dependency(from) else {
                    return ExportResolution::NotFound;
                };
                return self.resolve_export(graph, source, imported, visiting);
            }
        }
        for (from, alias) in &record.module.namespace_exports {
            if &**alias == name {
                let Some(source) = record.dependency(from) else {
                    return ExportResolution::NotFound;
                };
                if let Some(cached) = self
                    .module_cache
                    .get(source)
                    .or_else(|| graph.namespaces.get(source))
                {
                    return ExportResolution::Found(self.namespace_object(cached));
                }
                let Ok(values) = self.module_exports(graph, source, visiting) else {
                    return ExportResolution::NotFound;
                };
                return ExportResolution::Found(
                    self.namespace_object(&ModuleNamespace::new(values)),
                );
            }
        }
        if name == "default" {
            return ExportResolution::NotFound;
        }
        let mut found: Option<Value> = None;
        for from in &record.module.star_exports {
            let Some(source) = record.dependency(from) else {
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
        names.extend(
            record
                .module
                .reexports
                .iter()
                .map(|(_, _, exported)| exported.to_string()),
        );
        names.extend(
            record
                .module
                .namespace_exports
                .iter()
                .map(|(_, alias)| alias.to_string()),
        );
        let marker = (key.to_string(), "*".to_string());
        if !visiting.contains(&marker) {
            visiting.push(marker);
            for from in &record.module.star_exports {
                if let Some(source) = record.dependency(from) {
                    let starred = self.module_exports(graph, source, visiting)?;
                    names.extend(starred.into_keys().filter(|name| name != "default"));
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
        // verify indirect re-exports resolve unambiguously and non-circularly
        for key in graph.order.clone() {
            let reexports = {
                let record = &graph.records[&key];
                record
                    .module
                    .reexports
                    .iter()
                    .map(|(from, imported, exported)| {
                        let source = record
                            .dependency(from)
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
        // build shared namespace records before binding namespace imports
        for key in graph.order.clone() {
            let values = self.module_exports(graph, &key, &mut Vec::new())?;
            graph.namespaces.insert(key, ModuleNamespace::new(values));
        }
        for key in graph.order.clone() {
            let mut slots = Vec::new();
            {
                let record = &graph.records[&key];
                for (specifier, bindings) in &record.module.imports {
                    let source = record
                        .dependency(specifier)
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
                                    self.namespace_object(cached)
                                } else {
                                    let values =
                                        self.module_exports(graph, &source, &mut Vec::new())?;
                                    self.namespace_object(&ModuleNamespace::new(values))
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
            let mut scope = graph.records[&key].scope.borrow_mut();
            for (slot, value) in slots {
                scope.slots[slot as usize] = value;
            }
        }
        Ok(())
    }

    // runs a module after its dependencies; a module already running in a cycle is skipped
    fn evaluate(
        &mut self,
        graph: &mut ModuleGraph,
        key: &str,
        stack: &mut Vec<String>,
    ) -> Result<(), (String, ScriptError)> {
        if let Some(error_value) = self.module_errors.get(key).cloned() {
            return Err((key.to_string(), self.throw_value(error_value)));
        }
        let Some(record) = graph.records.get_mut(key) else {
            return Ok(());
        };
        if record.evaluated {
            return Ok(());
        }
        record.evaluated = true;
        stack.push(key.to_string());
        let dependencies = record
            .dependencies
            .iter()
            .map(|(_, key)| key.clone())
            .collect::<Vec<_>>();
        for dependency in dependencies {
            self.evaluate(graph, &dependency, stack)?;
        }
        let record = &graph.records[key];
        let (code, scope, url) = (
            record.module.code.clone(),
            record.scope.clone(),
            record.url.clone(),
        );
        let outcome = self
            .run_module_code(code, scope, url)
            .map_err(|error| (key.to_string(), error))?;
        if let Value::Promise(promise) = outcome {
            let rejected = {
                let mut data = promise.borrow_mut();
                if let PromiseOutcome::Rejected(reason) = data.outcome.clone() {
                    data.handled = true;
                    Some(reason)
                } else {
                    None
                }
            };
            if let Some(reason) = rejected {
                return Err((key.to_string(), self.throw_value(reason)));
            }
        }
        stack.pop();
        Ok(())
    }
}

fn module_reaches(graph: &ModuleGraph, start: &str, target: &str) -> bool {
    let mut visited = HashSet::default();
    let mut work = vec![start];
    while let Some(current) = work.pop() {
        if !visited.insert(current) {
            continue;
        }
        let Some(record) = graph.records.get(current) else {
            continue;
        };
        for (_, dep) in &record.dependencies {
            if dep == target {
                return true;
            }
            work.push(dep.as_str());
        }
    }
    false
}
