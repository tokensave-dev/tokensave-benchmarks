//! Finds where Python source code refers to a module-level function.
//!
//! References come from the syntax tree and are followed through imports, so a
//! comment, a string or an unrelated name such as `json.load` is not one. This
//! checks the answers of the measured tools and uses neither tool's index.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::ops::Range;
use std::path::Path;
use std::rc::Rc;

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

#[derive(Default)]
struct Scope {
    parent: Option<usize>,
    is_class: bool,
    imports: HashMap<String, Vec<Import>>,
    bindings: HashSet<String>,
    /// Names declared `global` or `nonlocal`.
    outer: HashSet<String>,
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

    /// Whether the code of another function or class uses the function. Files that only
    /// use it under a new name from another module are not searched.
    pub(crate) fn has_dependents(&self, function: Function<'_>) -> Result<bool> {
        for (file, text) in &self.texts {
            if !text.contains(function.name) {
                continue;
            }
            let module = self.module(file)?;
            for site in &module.uses {
                let Some(owner) = &site.owner else {
                    continue;
                };
                let is_own_body = file == function.file && **owner == *function.name;
                if !is_own_body && !site.is_import && self.refers(file, &module, site, function)? {
                    return Ok(true);
                }
            }
        }
        Ok(false)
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
            if (first..=last).contains(&site.line) && self.refers(file, &module, site, function)? {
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

    fn refers(
        &self,
        file: &str,
        module: &Module,
        site: &Use,
        function: Function<'_>,
    ) -> Result<bool> {
        let Some(head) = site.path.first() else {
            return Ok(false);
        };
        let mut current = Some(site.scope);
        while let Some(index) = current {
            let scope = &module.scopes[index];
            current = scope.parent;
            // Functions do not see the names of a class around them.
            if scope.is_class && index != site.scope {
                continue;
            }
            if scope.outer.contains(head) {
                continue;
            }
            if let Some(imports) = scope.imports.get(head) {
                for import in imports {
                    if self.import_refers(import, &site.path, function)? {
                        return Ok(true);
                    }
                }
                return Ok(false);
            }
            if index != 0 && scope.bindings.contains(head) {
                return Ok(false);
            }
        }
        self.exports(file, head, function, &mut HashSet::new())
    }

    /// Whether a prefix of the dotted name, such as `m.load` in
    /// `m.load.cache_clear`, is the function.
    fn import_refers(
        &self,
        import: &Import,
        path: &[String],
        function: Function<'_>,
    ) -> Result<bool> {
        let rest = &path[1..];
        let (module, members) = match import {
            Import::Root => (ModulePath::Absolute(path[0].clone()), rest),
            Import::Module(module) => (module.clone(), rest),
            Import::Member(module, name) => {
                if self.module_exports(module, name, function, &mut HashSet::new())? {
                    return Ok(true);
                }
                (module.join(std::slice::from_ref(name)), rest)
            }
        };
        for (depth, name) in members.iter().enumerate() {
            let module = module.join(&members[..depth]);
            if self.module_exports(&module, name, function, &mut HashSet::new())? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn module_exports(
        &self,
        module: &ModulePath,
        name: &str,
        function: Function<'_>,
        visited: &mut HashSet<(String, String)>,
    ) -> Result<bool> {
        for file in self.files(module) {
            if self.exports(&file, name, function, visited)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether a module-level name of the file is the function, directly or
    /// through imports.
    fn exports(
        &self,
        file: &str,
        name: &str,
        function: Function<'_>,
        visited: &mut HashSet<(String, String)>,
    ) -> Result<bool> {
        if file == function.file && name == function.name {
            return Ok(true);
        }
        if !visited.insert((file.to_owned(), name.to_owned())) {
            return Ok(false);
        }
        let module = self.module(file)?;
        for import in module.scopes[0].imports.get(name).into_iter().flatten() {
            if let Import::Member(from, member) = import {
                if self.module_exports(from, member, function, visited)? {
                    return Ok(true);
                }
            }
        }
        if name.starts_with('_') || module.scopes[0].bindings.contains(name) {
            return Ok(false);
        }
        for from in &module.stars {
            if self.module_exports(from, name, function, visited)? {
                return Ok(true);
            }
        }
        Ok(false)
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
    Ok(collector.module)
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

    fn open_scope(&mut self, place: &Place, is_class: bool) -> Place {
        self.module.scopes.push(Scope {
            parent: Some(place.scope),
            is_class,
            ..Scope::default()
        });
        Place {
            scope: self.module.scopes.len() - 1,
            ..place.clone()
        }
    }

    fn bind(&mut self, name: String, place: &Place) {
        self.module.scopes[place.scope].bindings.insert(name);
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
                let inner = self.open_scope(&name, false);
                self.parameters(field("parameters"), &name, &inner);
                self.push(field("return_type"), Role::Read, &name);
                self.push(field("body"), Role::Read, &inner);
            }
            "class_definition" => {
                let name = self.define(node, &place);
                let inner = self.open_scope(&name, true);
                self.push(field("superclasses"), Role::Read, &name);
                self.push(field("body"), Role::Read, &inner);
            }
            "lambda" => {
                let inner = self.open_scope(&place, false);
                self.parameters(field("parameters"), &place, &inner);
                self.push(field("body"), Role::Read, &inner);
            }
            "list_comprehension"
            | "set_comprehension"
            | "dictionary_comprehension"
            | "generator_expression" => {
                let inner = self.open_scope(&place, false);
                self.push_children(node, Role::Read, &inner);
            }
            "assignment" | "augmented_assignment" | "for_statement" | "for_in_clause" => {
                self.push(field("left"), Role::Bind, &place);
                for name in ["type", "right", "body", "alternative"] {
                    self.push(field(name), Role::Read, &place);
                }
            }
            "named_expression" => {
                self.push(field("name"), Role::Bind, &place);
                self.push(field("value"), Role::Read, &place);
            }
            "as_pattern_target" => self.push_children(node, Role::Bind, &place),
            "global_statement" | "nonlocal_statement" => {
                let mut cursor = node.walk();
                for name in node.named_children(&mut cursor) {
                    let name = self.text(name);
                    self.module.scopes[place.scope].outer.insert(name);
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
        let imports = source.lines().take_while(|line| is_import(&line)).count();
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
            assert_eq!(sources.has_dependents(LOAD)?, expected, "{source}");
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
        assert!(!sources.has_dependents(LOAD)?);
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
}
