//! Finds where Python source code refers to a module-level function.
//!
//! References come from the syntax tree and are followed through imports, so a
//! comment, a string or an unrelated name such as `json.load` is not one. This
//! checks the answers of the measured tools and uses neither tool's index.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::mem;
use std::ops::Range;
use std::path::Path;
use std::rc::Rc;
use std::slice;

use tokensave_core::extraction::ts_provider;
use tree_sitter::{Node, Parser};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// The Python files of a project. Files are parsed when first needed.
pub(crate) struct PythonSources {
    texts: BTreeMap<String, String>,
    /// Size on disk. Invalid UTF-8 can make the texts longer.
    bytes: usize,
    modules: RefCell<HashMap<String, Rc<Module>>>,
}

/// A module-level function, named by its file and name.
#[derive(Clone, Copy)]
pub(crate) struct Function<'a> {
    pub(crate) file: &'a str,
    pub(crate) name: &'a str,
}

/// The module that an import statement names, as a path without extension.
#[derive(Clone)]
enum ModulePath {
    /// Relative to an unknown import root.
    Absolute(String),
    /// Relative to the project root.
    Project(String),
}

impl ModulePath {
    fn join(&self, names: &[String]) -> Self {
        let join = |base: &String| {
            let mut path = base.clone();
            for name in names {
                if !path.is_empty() {
                    path.push('/');
                }
                path.push_str(name);
            }
            path
        };
        match self {
            Self::Absolute(path) => Self::Absolute(join(path)),
            Self::Project(path) => Self::Project(join(path)),
        }
    }
}

#[derive(Clone)]
enum Import {
    /// `import a.b` binds `a`, and the full path is spelled at each use.
    Root,
    /// `import a.b as m`.
    Module(ModulePath),
    /// `from a import b`, where `b` is a member or a submodule.
    Member(ModulePath, String),
}

#[derive(Clone, Copy, Default, PartialEq)]
enum ScopeKind {
    #[default]
    Module,
    Class,
    Function,
    Comprehension,
}

/// Where a `global` or `nonlocal` statement says that a name lives.
#[derive(Clone, Copy, PartialEq)]
enum Declared {
    Global,
    Nonlocal,
}

#[derive(Default)]
struct Scope {
    parent: Option<usize>,
    kind: ScopeKind,
    imports: HashMap<String, Vec<Import>>,
    /// How often each name is bound other than by an import.
    bindings: HashMap<String, usize>,
    declared: HashMap<String, Declared>,
}

/// Whether a name is the function.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Target {
    Yes,
    No,
    /// The name has several bindings, and only some of them are the function.
    /// Which one applies depends on the control flow.
    Ambiguous,
}

impl Target {
    /// Combines the bindings that one name can have.
    fn or_binding(bindings: impl IntoIterator<Item = Self>) -> Self {
        let mut bindings = bindings.into_iter();
        let first = bindings.next().unwrap_or(Self::No);
        if bindings.all(|binding| binding == first) {
            first
        } else {
            Self::Ambiguous
        }
    }
}

/// A name or dotted name that the code reads or imports.
struct Use {
    path: Vec<String>,
    is_import: bool,
    /// 1-based.
    line: usize,
    scope: usize,
    /// The outermost function or class around it.
    owner: Option<Rc<str>>,
}

/// Scope 0 is the module itself.
struct Module {
    scopes: Vec<Scope>,
    stars: Vec<ModulePath>,
    uses: Vec<Use>,
    /// Lines of the decorators of each module-level definition.
    decorators: HashMap<String, Range<usize>>,
}

impl PythonSources {
    pub(crate) fn read(root: &Path) -> Result<Self> {
        let mut sources = Self {
            texts: BTreeMap::new(),
            bytes: 0,
            modules: RefCell::default(),
        };
        sources.read_directory(root, root)?;
        Ok(sources)
    }

    fn read_directory(&mut self, root: &Path, directory: &Path) -> Result<()> {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            let path = entry.path();
            if kind.is_dir() && entry.file_name() != ".git" {
                self.read_directory(root, &path)?;
            } else if kind.is_file() && path.extension() == Some("py".as_ref()) {
                let file = path.strip_prefix(root)?.to_string_lossy().into_owned();
                let content = fs::read(&path)?;
                self.bytes += content.len();
                let text = String::from_utf8_lossy(&content).into_owned();
                self.texts.insert(file, text);
            }
        }
        Ok(())
    }

    pub(crate) fn bytes(&self) -> usize {
        self.bytes
    }

    pub(crate) fn texts(&self) -> &BTreeMap<String, String> {
        &self.texts
    }

    /// Whether this line (1-based) belongs to a decorator of the function itself.
    pub(crate) fn is_own_decorator(
        &self,
        file: &str,
        line: usize,
        function: Function<'_>,
    ) -> Result<bool> {
        if file != function.file || !self.texts.contains_key(file) {
            return Ok(false);
        }
        let module = self.module(file)?;
        let decorators = module.decorators.get(function.name);
        Ok(decorators.is_some_and(|lines| lines.contains(&line)))
    }

    /// Whether another function or class uses the function, and every use of its
    /// name is certain. An ambiguous use could make a correct answer look wrong.
    pub(crate) fn has_certain_dependents(&self, function: Function<'_>) -> Result<bool> {
        let own_name = [function.name.to_owned()];
        if self.module_name(function.file, &own_name, function, &mut Vec::new())? != Target::Yes {
            return Ok(false);
        }
        let mut has_dependents = false;
        // Other modules can import the function under a new name.
        let mut names = own_name.to_vec();
        let mut next = 0;
        while let Some(name) = names.get(next).cloned() {
            next += 1;
            for (file, text) in &self.texts {
                if !text.contains(&name) {
                    continue;
                }
                let module = self.module(file)?;
                for site in &module.uses {
                    match self.target(file, &module, site, function)? {
                        Target::No => continue,
                        Target::Ambiguous => return Ok(false),
                        Target::Yes => {}
                    }
                    if site.is_import {
                        let local = &site.path[0];
                        if !names.contains(local) {
                            names.push(local.clone());
                        }
                    } else if let Some(owner) = &site.owner {
                        has_dependents |= file != function.file || **owner != *function.name;
                    }
                }
            }
        }
        Ok(has_dependents)
    }

    /// Whether these lines of a file (1-based, inclusive) use or import the
    /// function.
    pub(crate) fn lines_refer(
        &self,
        file: &str,
        first: usize,
        last: usize,
        function: Function<'_>,
    ) -> Result<bool> {
        if !self.texts.contains_key(file) {
            return Ok(false);
        }
        let module = self.module(file)?;
        for site in &module.uses {
            if (first..=last).contains(&site.line)
                && self.target(file, &module, site, function)? == Target::Yes
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn module(&self, file: &str) -> Result<Rc<Module>> {
        if let Some(module) = self.modules.borrow().get(file) {
            return Ok(Rc::clone(module));
        }
        let text = self.texts.get(file).ok_or("unknown Python file")?;
        let module = Rc::new(parse(file, text)?);
        self.modules
            .borrow_mut()
            .insert(file.to_owned(), Rc::clone(&module));
        Ok(module)
    }

    /// Resolves a use with Python's scoping rules.
    fn target(
        &self,
        file: &str,
        module: &Module,
        site: &Use,
        function: Function<'_>,
    ) -> Result<Target> {
        let head = &site.path[0];
        // What the name can be in the class bodies passed so far.
        let mut found = Vec::new();
        let mut current = site.scope;
        while let Some(parent) = module.scopes[current].parent {
            let scope = &module.scopes[current];
            let index = mem::replace(&mut current, parent);
            // Functions do not see the names of a class around them.
            if scope.kind == ScopeKind::Class && index != site.scope {
                continue;
            }
            match scope.declared.get(head) {
                Some(Declared::Global) => {
                    current = 0;
                    continue;
                }
                Some(Declared::Nonlocal) => continue,
                None => {}
            }
            let imports = scope.imports.get(head);
            let is_bound = scope.bindings.contains_key(head);
            if imports.is_none() && !is_bound {
                continue;
            }
            for import in imports.into_iter().flatten() {
                found.push(self.import_target(import, &site.path, function, &mut Vec::new())?);
            }
            if is_bound {
                found.push(Target::No);
            }
            // Before a class body binds a name, it reads the one around it.
            if scope.kind != ScopeKind::Class {
                return Ok(Target::or_binding(found));
            }
        }
        found.push(self.module_name(file, &site.path, function, &mut Vec::new())?);
        Ok(Target::or_binding(found))
    }

    /// Resolves a dotted name at the module level of a file. `active` has the
    /// names being resolved, because modules can import each other.
    fn module_name(
        &self,
        file: &str,
        path: &[String],
        function: Function<'_>,
        active: &mut Vec<(String, String)>,
    ) -> Result<Target> {
        let head = &path[0];
        let key = (file.to_owned(), head.clone());
        if active.contains(&key) {
            return Ok(Target::No);
        }
        active.push(key);
        let module = self.module(file)?;
        let mut found = Vec::new();
        for import in module.scopes[0].imports.get(head).into_iter().flatten() {
            found.push(self.import_target(import, path, function, active)?);
        }
        let mut others = module.scopes[0].bindings.get(head).copied().unwrap_or(0);
        if file == function.file && head == function.name && others > 0 {
            found.push(Target::Yes);
            others -= 1;
        }
        if others > 0 {
            found.push(Target::No);
        }
        if !head.starts_with('_') {
            for from in &module.stars {
                let star = self.member(from, head, function, active)?;
                if star != Target::No {
                    found.push(star);
                }
            }
        }
        active.pop();
        Ok(Target::or_binding(found))
    }

    /// Resolves a dotted name whose first part comes from this import. A prefix
    /// such as `m.load` in `m.load.cache_clear` is enough.
    fn import_target(
        &self,
        import: &Import,
        path: &[String],
        function: Function<'_>,
        active: &mut Vec<(String, String)>,
    ) -> Result<Target> {
        let members = &path[1..];
        let module = match import {
            Import::Root => ModulePath::Absolute(path[0].clone()),
            Import::Module(module) => module.clone(),
            Import::Member(module, name) => {
                let target = self.member(module, name, function, active)?;
                if target != Target::No {
                    return Ok(target);
                }
                module.join(slice::from_ref(name))
            }
        };
        for (depth, name) in members.iter().enumerate() {
            let target = self.member(&module.join(&members[..depth]), name, function, active)?;
            if target != Target::No {
                return Ok(target);
            }
        }
        Ok(Target::No)
    }

    /// Resolves a member of a module. The path can match several files, and one
    /// that does not have the function is not the imported one.
    fn member(
        &self,
        module: &ModulePath,
        name: &str,
        function: Function<'_>,
        active: &mut Vec<(String, String)>,
    ) -> Result<Target> {
        for file in self.files(module) {
            let target = self.module_name(&file, &[name.to_owned()], function, active)?;
            if target != Target::No {
                return Ok(target);
            }
        }
        Ok(Target::No)
    }

    fn files(&self, module: &ModulePath) -> Vec<String> {
        let candidates = |path: &str| [format!("{path}.py"), format!("{path}/__init__.py")];
        match module {
            ModulePath::Project(path) if path.is_empty() => {
                let file = "__init__.py".to_owned();
                self.texts
                    .contains_key(&file)
                    .then_some(file)
                    .into_iter()
                    .collect()
            }
            ModulePath::Project(path) => candidates(path)
                .into_iter()
                .filter(|file| self.texts.contains_key(file))
                .collect(),
            ModulePath::Absolute(path) => {
                let candidates = candidates(path);
                let is_match = |file: &&String| {
                    candidates.iter().any(|candidate| {
                        file.strip_suffix(candidate.as_str())
                            .is_some_and(|root| self.is_import_root(root))
                    })
                };
                self.texts.keys().filter(is_match).cloned().collect()
            }
        }
    }

    /// Whether absolute imports can start in this directory, which is empty or
    /// ends with a slash. A package is imported by its own name instead.
    fn is_import_root(&self, directory: &str) -> bool {
        directory.is_empty()
            || (directory.ends_with('/')
                && !self.texts.contains_key(&format!("{directory}__init__.py")))
    }
}

fn parse(file: &str, text: &str) -> Result<Module> {
    let language = ts_provider::try_language("python").ok_or("the Python grammar is missing")?;
    let mut parser = Parser::new();
    parser.set_language(&language)?;
    let tree = parser.parse(text, None).ok_or("Python parsing stopped")?;
    let mut collector = Collector {
        file,
        text,
        module: Module {
            scopes: vec![Scope::default()],
            stars: Vec::new(),
            uses: Vec::new(),
            decorators: HashMap::new(),
        },
        pending: Vec::new(),
    };
    collector.pending.push(Visit {
        node: tree.root_node(),
        role: Role::Read,
        place: Place::default(),
    });
    // An explicit stack, because generated code can nest very deeply.
    while let Some(visit) = collector.pending.pop() {
        collector.visit(visit);
    }
    let mut module = collector.module;
    module.apply_declarations();
    Ok(module)
}

impl Module {
    /// Moves names bound under `global` and `nonlocal` to the scope they are in.
    fn apply_declarations(&mut self) {
        for index in 1..self.scopes.len() {
            let declared: Vec<_> = self.scopes[index]
                .declared
                .iter()
                .map(|(name, declared)| (name.clone(), *declared))
                .collect();
            for (name, declared) in declared {
                let count = self.scopes[index].bindings.remove(&name).unwrap_or(0);
                let imports = self.scopes[index].imports.remove(&name).unwrap_or_default();
                let mut owner = 0;
                if declared == Declared::Nonlocal {
                    let mut parent = self.scopes[index].parent;
                    while let Some(candidate) = parent {
                        let scope = &self.scopes[candidate];
                        if scope.kind == ScopeKind::Function
                            && (scope.bindings.contains_key(&name)
                                || scope.imports.contains_key(&name))
                        {
                            owner = candidate;
                            break;
                        }
                        parent = scope.parent;
                    }
                }
                let scope = &mut self.scopes[owner];
                if count > 0 {
                    *scope.bindings.entry(name.clone()).or_default() += count;
                }
                if !imports.is_empty() {
                    scope.imports.entry(name).or_default().extend(imports);
                }
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Role {
    Read,
    /// An assignment target, parameter or other pattern that binds names.
    Bind,
}

#[derive(Clone, Default)]
struct Place {
    scope: usize,
    owner: Option<Rc<str>>,
    /// The line to report in place of the real one.
    line: Option<usize>,
}

struct Visit<'tree> {
    node: Node<'tree>,
    role: Role,
    place: Place,
}

struct Collector<'a, 'tree> {
    file: &'a str,
    text: &'a str,
    module: Module,
    pending: Vec<Visit<'tree>>,
}

impl<'tree> Collector<'_, 'tree> {
    fn text(&self, node: Node<'_>) -> String {
        self.text[node.byte_range()].to_owned()
    }

    fn push(&mut self, node: Option<Node<'tree>>, role: Role, place: &Place) {
        if let Some(node) = node {
            let place = place.clone();
            self.pending.push(Visit { node, role, place });
        }
    }

    fn push_children(&mut self, node: Node<'tree>, role: Role, place: &Place) {
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            self.push(Some(child), role, place);
        }
    }

    /// Pushes every child with this field name.
    fn push_fields(&mut self, node: Node<'tree>, name: &str, role: Role, place: &Place) {
        let mut cursor = node.walk();
        for child in node.children_by_field_name(name, &mut cursor) {
            self.push(Some(child), role, place);
        }
    }

    fn open_scope(&mut self, place: &Place, kind: ScopeKind) -> Place {
        self.module.scopes.push(Scope {
            parent: Some(place.scope),
            kind,
            ..Scope::default()
        });
        Place {
            scope: self.module.scopes.len() - 1,
            ..place.clone()
        }
    }

    fn bind(&mut self, name: String, place: &Place) {
        *self.module.scopes[place.scope]
            .bindings
            .entry(name)
            .or_default() += 1;
    }

    fn add_use(&mut self, node: Node<'_>, path: Vec<String>, place: Place) {
        self.module.uses.push(Use {
            path,
            is_import: false,
            line: place.line.unwrap_or(node.start_position().row + 1),
            scope: place.scope,
            owner: place.owner,
        });
    }

    fn visit(&mut self, visit: Visit<'tree>) {
        let Visit { node, role, place } = visit;
        let field = |name: &str| node.child_by_field_name(name);
        match node.kind() {
            "comment" => {}
            "identifier" if role == Role::Bind => self.bind(self.text(node), &place),
            "identifier" => self.add_use(node, vec![self.text(node)], place),
            // `m.load = ...` replaces the attribute and only reads `m`.
            "attribute" if role == Role::Bind => self.push(field("object"), Role::Read, &place),
            "attribute" => match self.dotted(node) {
                Some(path) => self.add_use(node, path, place),
                None => self.push(field("object"), Role::Read, &place),
            },
            // `x[i] = ...` and `f().x = ...` read their parts.
            "subscript" | "call" => self.push_children(node, Role::Read, &place),
            "keyword_argument" => self.push(field("value"), Role::Read, &place),
            "decorated_definition" => self.decorated(node, &place),
            "function_definition" => {
                let name = self.define(node, &place);
                let inner = self.open_scope(&name, ScopeKind::Function);
                self.parameters(field("parameters"), &name, &inner);
                self.push(field("type_parameters"), Role::Bind, &inner);
                self.push(field("return_type"), Role::Read, &name);
                self.push(field("body"), Role::Read, &inner);
            }
            "class_definition" => {
                let name = self.define(node, &place);
                let inner = self.open_scope(&name, ScopeKind::Class);
                self.push(field("type_parameters"), Role::Bind, &inner);
                self.push(field("superclasses"), Role::Read, &name);
                self.push(field("body"), Role::Read, &inner);
            }
            "lambda" => {
                let inner = self.open_scope(&place, ScopeKind::Function);
                self.parameters(field("parameters"), &place, &inner);
                self.push(field("body"), Role::Read, &inner);
            }
            "list_comprehension"
            | "set_comprehension"
            | "dictionary_comprehension"
            | "generator_expression" => {
                let inner = self.open_scope(&place, ScopeKind::Comprehension);
                let mut is_first = true;
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    if child.kind() == "for_in_clause" && mem::take(&mut is_first) {
                        // Python evaluates the first iterable outside.
                        self.push_fields(child, "left", Role::Bind, &inner);
                        self.push_fields(child, "right", Role::Read, &place);
                    } else {
                        self.push(Some(child), Role::Read, &inner);
                    }
                }
            }
            "assignment"
            | "augmented_assignment"
            | "for_statement"
            | "for_in_clause"
            | "type_alias_statement" => {
                self.push_fields(node, "left", Role::Bind, &place);
                for name in ["type", "right", "body", "alternative"] {
                    self.push_fields(node, name, Role::Read, &place);
                }
            }
            "named_expression" => {
                // `:=` binds outside the comprehensions around it.
                let mut target = place.clone();
                while let Scope {
                    kind: ScopeKind::Comprehension,
                    parent: Some(parent),
                    ..
                } = &self.module.scopes[target.scope]
                {
                    target.scope = *parent;
                }
                self.push(field("name"), Role::Bind, &target);
                self.push(field("value"), Role::Read, &place);
            }
            "delete_statement" => self.push_children(node, Role::Bind, &place),
            // `T: bound` in type parameters.
            "constrained_type" => {
                self.push(node.named_child(0), role, &place);
                self.push(node.named_child(1), Role::Read, &place);
            }
            "case_pattern" => self.push_children(node, Role::Bind, &place),
            "class_pattern" => {
                self.push(node.named_child(0), Role::Read, &place);
                let mut cursor = node.walk();
                for argument in node.named_children(&mut cursor).skip(1) {
                    self.push(Some(argument), Role::Bind, &place);
                }
            }
            "keyword_pattern" => self.push(node.named_child(1), Role::Bind, &place),
            // In a pattern, `load` captures a value and `a.load` reads one.
            "dotted_name" => {
                let path: Vec<_> = self.text(node).split('.').map(str::to_owned).collect();
                if role == Role::Bind && path.len() == 1 {
                    self.bind(self.text(node), &place);
                } else {
                    self.add_use(node, path, place);
                }
            }
            "as_pattern_target" => self.push_children(node, Role::Bind, &place),
            kind @ ("global_statement" | "nonlocal_statement") => {
                let declared = if kind == "global_statement" {
                    Declared::Global
                } else {
                    Declared::Nonlocal
                };
                let mut cursor = node.walk();
                for name in node.named_children(&mut cursor) {
                    let name = self.text(name);
                    self.module.scopes[place.scope]
                        .declared
                        .insert(name, declared);
                }
            }
            "import_statement" => self.import(node, &place),
            "import_from_statement" => self.import_from(node, &place),
            "future_import_statement" => {}
            _ => self.push_children(node, role, &place),
        }
    }

    /// Binds the name of a definition and returns the place of its header.
    fn define(&mut self, node: Node<'tree>, place: &Place) -> Place {
        let name = node
            .child_by_field_name("name")
            .map(|name| self.text(name))
            .unwrap_or_default();
        self.bind(name.clone(), place);
        Place {
            scope: place.scope,
            owner: Some(place.owner.clone().unwrap_or_else(|| name.into())),
            line: None,
        }
    }

    /// Tools differ in whether a definition starts at its decorators, so their
    /// references count both there and at the line of the definition itself.
    fn decorated(&mut self, node: Node<'tree>, place: &Place) {
        let Some(definition) = node.child_by_field_name("definition") else {
            return;
        };
        let name = definition.child_by_field_name("name");
        let name: Option<Rc<str>> = name.map(|name| self.text(name).into());
        let line = definition.start_position().row + 1;
        if let (0, Some(name)) = (place.scope, &name) {
            let lines = node.start_position().row + 1..line;
            self.module.decorators.insert(name.to_string(), lines);
        }
        let own_line = Place {
            scope: place.scope,
            owner: place.owner.clone().or(name),
            line: None,
        };
        let definition_line = Place {
            line: Some(line),
            ..own_line.clone()
        };
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            if child.kind() == "decorator" {
                self.push_children(child, Role::Read, &own_line);
                self.push_children(child, Role::Read, &definition_line);
            }
        }
        self.push(Some(definition), Role::Read, place);
    }

    /// Parameters bind inside the function. Their defaults and annotations are
    /// read outside it.
    fn parameters(&mut self, node: Option<Node<'tree>>, outer: &Place, inner: &Place) {
        let Some(node) = node else {
            return;
        };
        let mut cursor = node.walk();
        for parameter in node.named_children(&mut cursor) {
            let annotation = parameter.child_by_field_name("type");
            self.push(annotation, Role::Read, outer);
            self.push(parameter.child_by_field_name("value"), Role::Read, outer);
            match parameter.kind() {
                "default_parameter" | "typed_default_parameter" => {
                    self.push(parameter.child_by_field_name("name"), Role::Bind, inner);
                }
                "typed_parameter" => {
                    self.push(parameter.named_child(0), Role::Bind, inner);
                }
                _ => self.push(Some(parameter), Role::Bind, inner),
            }
        }
    }

    /// The names of `a.b.c`, or `None` when the expression is not that simple.
    fn dotted(&self, node: Node<'_>) -> Option<Vec<String>> {
        let mut path = Vec::new();
        let mut current = node;
        while current.kind() == "attribute" {
            path.push(self.text(current.child_by_field_name("attribute")?));
            current = current.child_by_field_name("object")?;
        }
        if current.kind() != "identifier" {
            return None;
        }
        path.push(self.text(current));
        path.reverse();
        Some(path)
    }

    fn add_import(&mut self, local: String, import: Import, place: &Place) {
        let imports = &mut self.module.scopes[place.scope].imports;
        imports.entry(local).or_default().push(import);
    }

    fn import(&mut self, node: Node<'tree>, place: &Place) {
        let mut cursor = node.walk();
        for name in node.children_by_field_name("name", &mut cursor) {
            if let Some((module, alias)) = self.aliased(name) {
                let module = ModulePath::Absolute(module.replace('.', "/"));
                self.add_import(alias, Import::Module(module), place);
            } else {
                let module = self.text(name);
                let root = module.split('.').next().unwrap_or_default().to_owned();
                self.add_import(root, Import::Root, place);
            }
        }
    }

    fn import_from(&mut self, node: Node<'tree>, place: &Place) {
        let Some(module) = node.child_by_field_name("module_name") else {
            return;
        };
        let module = self.module_path(&self.text(module));
        let mut cursor = node.walk();
        if node
            .named_children(&mut cursor)
            .any(|child| child.kind() == "wildcard_import")
        {
            self.module.stars.push(module);
            return;
        }
        let mut cursor = node.walk();
        for name in node.children_by_field_name("name", &mut cursor) {
            let (member, local) = self.aliased(name).unwrap_or_else(|| {
                let name = self.text(name);
                (name.clone(), name)
            });
            self.module.uses.push(Use {
                path: vec![local.clone()],
                is_import: true,
                line: name.start_position().row + 1,
                scope: place.scope,
                owner: place.owner.clone(),
            });
            self.add_import(local, Import::Member(module.clone(), member), place);
        }
    }

    fn aliased(&self, node: Node<'_>) -> Option<(String, String)> {
        if node.kind() != "aliased_import" {
            return None;
        }
        let name = node.child_by_field_name("name")?;
        let alias = node.child_by_field_name("alias")?;
        Some((self.text(name), self.text(alias)))
    }

    fn module_path(&self, module: &str) -> ModulePath {
        let name = module.trim_start_matches('.');
        let dots = module.len() - name.len();
        let name = name.trim().replace('.', "/");
        if dots == 0 {
            return ModulePath::Absolute(name);
        }
        let mut directory = self.file;
        for _ in 0..dots {
            directory = directory.rsplit_once('/').map_or("", |(parent, _)| parent);
        }
        let base = ModulePath::Project(directory.to_owned());
        if name.is_empty() {
            base
        } else {
            base.join(&[name])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOAD: Function<'static> = Function {
        file: "pkg/a.py",
        name: "load",
    };

    /// Whether a function in `file` with this source refers to `pkg/a.py::load`.
    fn refers_from(file: &str, source: &str) -> Result<bool> {
        let files = [
            ("pkg/__init__.py", "from .a import load as public\n"),
            ("pkg/a.py", "def load(x):\n    return x\n"),
            ("pkg/star.py", "from .a import *\n"),
            (file, source),
        ];
        let is_import = |line: &&str| line.trim_start().starts_with("from ");
        let imports = source.lines().take_while(|line| is_import(line)).count();
        project(&files)?.lines_refer(file, imports + 1, source.lines().count(), LOAD)
    }

    fn project(files: &[(&str, &str)]) -> Result<PythonSources> {
        let root = tempfile::tempdir()?;
        for (file, text) in files {
            let path = root.path().join(file);
            fs::create_dir_all(path.parent().ok_or("missing parent")?)?;
            fs::write(path, text)?;
        }
        PythonSources::read(root.path())
    }

    #[test]
    fn references_are_followed_through_imports() -> Result<()> {
        for source in [
            "from pkg.a import load\ndef f():\n    return load(1)\n",
            "from pkg.a import load as l\ndef f():\n    return l(1)\n",
            "from pkg import public\ndef f():\n    return public(1)\n",
            "from pkg.star import load\ndef f():\n    return load(1)\n",
            "from pkg.a import *\ndef f():\n    return load(1)\n",
            "import pkg.a\ndef f():\n    return pkg.a.load(1)\n",
            "import pkg.a as m\ndef f():\n    m.load.cache_clear()\n",
            "from pkg import a\ndef f():\n    return a.load(1)\n",
            "def f():\n    from pkg.a import load\n    return load(1)\n",
            "from pkg.a import load\ndef f(x=load):\n    return x\n",
            "from pkg.a import load\n@load\ndef f():\n    pass\n",
            "from pkg.a import load\nclass C:\n    load = 1\n    def f(self):\n        load(1)\n",
            "from pkg.a import load\ndef f():\n    return f'{load(1)}'\n",
            "from pkg.a import load\ndef f():\n    return [load(x) for x in y]\n",
            "from pkg.a import load\ndef f():\n    return [0 for load in load([1])]\n",
            "from pkg.a import load\ndef f():\n    global load\n    return load(1)\n",
            "from pkg.a import load\ndef f(x):\n    match x:\n        case load(): pass\n",
        ] {
            assert!(refers_from("b.py", source)?, "{source}");
        }
        let relative = "from .a import load\ndef f():\n    return load(1)\n";
        assert!(refers_from("pkg/b.py", relative)?);
        Ok(())
    }

    #[test]
    fn mentions_that_are_not_references_do_not_count() -> Result<()> {
        for source in [
            "def f():\n    return 'load'\n",
            "def f():\n    # load(1)\n    return 1\n",
            "def f():\n    \"\"\"Calls load.\"\"\"\n",
            "from pkg.a import load\ndef f():\n    return 'load'\n",
            "import json\ndef f(x):\n    return json.load(x)\n",
            "from json import load\ndef f(x):\n    return load(x)\n",
            "def f(self):\n    return self.load()\n",
            "from pkg.a import load\ndef f(load):\n    return load(1)\n",
            "from pkg.a import load\ndef f():\n    load = g()\n    return load\n",
            "from pkg.a import load\ndef f():\n    return g(load=1)\n",
            "from pkg.a import load\ndef f():\n    return [load for load in y]\n",
            "from pkg.a import load\ndef f():\n    return [0 for x in y for load in load(x)]\n",
            "from pkg.a import load\ndef f(x):\n    match x:\n        case load: return load\n",
            "from pkg.a import load\ndef f():\n    [load := x for x in y]\n    return load\n",
            "import pkg.a\ndef f():\n    pkg.a.load = 1\n",
            "def f():\n    return load(1)\n",
        ] {
            assert!(!refers_from("b.py", source)?, "{source}");
        }
        Ok(())
    }

    #[test]
    fn only_other_definitions_are_dependents() -> Result<()> {
        for (source, expected) in [
            ("def load(x):\n    return x\n\n\nload(1)\n", false),
            ("def load(x):\n    return load(x)\n", false),
            (
                "def load(x):\n    return x\n\n\ndef f():\n    load(1)\n",
                true,
            ),
        ] {
            let sources = project(&[("pkg/a.py", source)])?;
            assert_eq!(sources.has_certain_dependents(LOAD)?, expected, "{source}");
        }
        Ok(())
    }

    #[test]
    fn decorators_count_at_their_own_line_and_the_definition() -> Result<()> {
        let source = "def load(x):\n    return x\n\n\n@load\ndef f():\n    pass\n";
        let sources = project(&[("pkg/a.py", source)])?;
        assert!(sources.lines_refer("pkg/a.py", 5, 5, LOAD)?);
        assert!(sources.lines_refer("pkg/a.py", 6, 7, LOAD)?);
        assert!(!sources.lines_refer("pkg/a.py", 7, 7, LOAD)?);
        Ok(())
    }

    #[test]
    fn imports_refer_to_the_function_but_are_not_dependents() -> Result<()> {
        let sources = project(&[
            ("pkg/__init__.py", ""),
            (
                "pkg/a.py",
                "@cached\n@other(\n    1)\ndef load(x):\n    return x\n",
            ),
            (
                "b.py",
                "from pkg.a import (\n    other,\n    load,\n)\nfrom json import load as l\n",
            ),
        ])?;
        assert!(sources.lines_refer("b.py", 1, 4, LOAD)?);
        assert!(!sources.lines_refer("b.py", 5, 5, LOAD)?);
        assert!(!sources.has_certain_dependents(LOAD)?);
        for (file, line, expected) in [
            ("pkg/a.py", 1, true),
            ("pkg/a.py", 3, true),
            ("pkg/a.py", 4, false),
            ("b.py", 1, false),
        ] {
            assert_eq!(
                sources.is_own_decorator(file, line, LOAD)?,
                expected,
                "{file}:{line}"
            );
        }
        Ok(())
    }

    /// Whether `pkg/a.py::load` can be sampled next to these files.
    fn is_sampled(files: &[(&str, &str)]) -> Result<bool> {
        let mut all = vec![
            ("pkg/__init__.py", ""),
            ("pkg/a.py", "def load(x):\n    return x\n"),
            (
                "user.py",
                "from pkg.a import load\ndef user():\n    return load(1)\n",
            ),
        ];
        all.extend(files);
        project(&all)?.has_certain_dependents(LOAD)
    }

    #[test]
    fn replaced_names_are_not_references_and_are_not_sampled() -> Result<()> {
        let caller = "def caller():\n    return load(1)\n";
        for replacement in [
            "load = lambda x: -x\n",
            "def load(x): return -x\n",
            "for load in []: pass\n",
            "del load\n",
            "def reset():\n    global load\n    load = None\n",
            "try:\n    from json import load\nexcept ImportError: pass\n",
        ] {
            let source = format!("from pkg.a import load\n{replacement}{caller}");
            let lines = source.lines().count();
            let sources = project(&[
                ("pkg/__init__.py", ""),
                ("pkg/a.py", "def load(x):\n    return x\n"),
                ("b.py", &source),
            ])?;
            assert!(
                !sources.lines_refer("b.py", lines - 1, lines, LOAD)?,
                "{source}"
            );
            assert!(!is_sampled(&[("b.py", &source)])?, "{source}");
        }
        // The module of the function replaces it, or it has another name there.
        let replaced = "def load(x):\n    return x\nload = cache(load)\n";
        assert!(!is_sampled(&[("pkg/a.py", replaced)])?);
        assert!(!is_sampled(&[
            ("pkg/b.py", "from pkg.a import load as l\n"),
            (
                "c.py",
                "from pkg.b import l\nl = 1\ndef f():\n    return l\n"
            ),
        ])?);
        Ok(())
    }

    #[test]
    fn local_names_do_not_make_a_function_ambiguous() -> Result<()> {
        for source in [
            "",
            "def f(load):\n    return load(1)\n",
            "import json\ndef f(x):\n    return json.load(x)\n",
            "from json import load\nload = 1\ndef f():\n    return load\n",
            "try:\n    from pkg.a import load\nexcept ImportError:\n    from pkg.star import load\ndef f():\n    return load\n",
        ] {
            let star = ("pkg/star.py", "from .a import *\n");
            assert!(is_sampled(&[("b.py", source), star])?, "{source}");
        }
        Ok(())
    }

    #[test]
    fn class_bodies_read_outer_names_until_they_bind_them() -> Result<()> {
        let source = "from pkg.a import load\nclass C:\n    load = load\n";
        assert!(!is_sampled(&[("b.py", source)])?);
        let source = "from pkg.a import load\nclass C:\n    size = load(1)\n";
        assert!(is_sampled(&[("b.py", source)])?);
        Ok(())
    }
}
