use std::fs;
use std::path::{Path, PathBuf};

use proc_macro2::Span;
use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use syn::{
    Arm, Attribute, BinOp, Expr, ExprIf, ExprWhile, File, ImplItemFn, Item, ItemConst, ItemEnum,
    ItemFn, ItemImpl, ItemMacro, ItemMod, ItemStatic, ItemStruct, ItemTrait, ItemType, ItemUse,
    Macro, Meta, Stmt, TraitItemFn, UnOp,
};

pub const CORE_CRATES: &[&str] = &[
    "pico-hal-traits",
    "pico-exec",
    "pico-pipe",
    "pico-flashfs",
    "pico-vfs",
    "pico-shell",
    "pico-tools",
    "pico-net-svc",
    "pico-kernel",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViolationKind {
    TooManyBoolConditions { count: usize },
    ForbiddenMethodCall { method: String },
    ForbiddenMacro { name: String },
    UncheckedIndexing,
    ForbiddenCoverageAttr { attr: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation {
    pub file: PathBuf,
    pub line: usize,
    pub col: usize,
    pub kind: ViolationKind,
}

impl std::fmt::Display for Violation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let msg = match &self.kind {
            ViolationKind::TooManyBoolConditions { count } => format!(
                "boolean decision has {count} atomic conditions (max 2 allowed for structural MC/DC)"
            ),
            ViolationKind::ForbiddenMethodCall { method } => {
                format!("forbidden panic-prone method call `.{method}()`")
            }
            ViolationKind::ForbiddenMacro { name } => {
                format!("forbidden panic-prone macro `{name}!`")
            }
            ViolationKind::UncheckedIndexing => {
                "unchecked indexing `[...]` is forbidden; use `.get(...)`".to_string()
            }
            ViolationKind::ForbiddenCoverageAttr { attr } => {
                format!("coverage suppression attribute `{attr}` is forbidden in non-test code")
            }
        };
        write!(
            f,
            "{}:{}:{}: {msg}",
            self.file.display(),
            self.line,
            self.col
        )
    }
}

pub fn run_ast_check(workspace_root: &Path, crates: &[&str]) -> Result<(), String> {
    let mut all_violations = Vec::new();
    let mut files_checked = 0usize;

    for krate in crates {
        let src_dir = workspace_root.join("crates").join(krate).join("src");
        if !src_dir.is_dir() {
            return Err(format!(
                "core crate source directory missing: {}",
                src_dir.display()
            ));
        }
        let mut rs_files = Vec::new();
        collect_rs_files(&src_dir, &mut rs_files)?;
        rs_files.sort();
        for file_path in rs_files {
            files_checked += 1;
            let src = fs::read_to_string(&file_path)
                .map_err(|e| format!("failed to read {}: {e}", file_path.display()))?;
            let rel = file_path
                .strip_prefix(workspace_root)
                .unwrap_or(&file_path)
                .to_path_buf();
            let mut violations = check_source_str(&rel, &src)?;
            all_violations.append(&mut violations);
        }
    }

    if all_violations.is_empty() {
        println!(
            "AST structural MC/DC check passed ({files_checked} source files across {} core crates).",
            crates.len()
        );
        Ok(())
    } else {
        for v in &all_violations {
            eprintln!("error: {v}");
        }
        Err(format!(
            "AST structural MC/DC check failed with {} violation(s)",
            all_violations.len()
        ))
    }
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries = fs::read_dir(dir)
        .map_err(|e| format!("failed to read directory {}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("dir entry error in {}: {e}", dir.display()))?;
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(&path, out)?;
        } else if path.extension().and_then(|s| s.to_str()) == Some("rs") {
            out.push(path);
        }
    }
    Ok(())
}

pub fn check_source_str(path: &Path, src: &str) -> Result<Vec<Violation>, String> {
    let syntax: File =
        syn::parse_file(src).map_err(|e| format!("failed to parse {}: {e}", path.display()))?;
    let mut visitor = AstMcdcVisitor {
        file: path.to_path_buf(),
        violations: Vec::new(),
    };
    visitor.visit_file(&syntax);
    Ok(visitor.violations)
}

struct AstMcdcVisitor {
    file: PathBuf,
    violations: Vec<Violation>,
}

impl AstMcdcVisitor {
    fn push(&mut self, span: Span, kind: ViolationKind) {
        let start = span.start();
        self.violations.push(Violation {
            file: self.file.clone(),
            line: start.line,
            col: start.column + 1,
            kind,
        });
    }

    fn check_attrs(&mut self, attrs: &[Attribute]) {
        for attr in attrs {
            if let Some(name) = forbidden_coverage_attr_name(attr) {
                self.push(
                    attr.span(),
                    ViolationKind::ForbiddenCoverageAttr { attr: name },
                );
            }
        }
    }

    fn check_bool_decision(&mut self, expr: &Expr) {
        let count = count_atomic_conditions(expr);
        if count > 2 {
            self.push(expr.span(), ViolationKind::TooManyBoolConditions { count });
        }
        self.visit_bool_leaves(expr);
    }

    fn visit_bool_leaves(&mut self, expr: &Expr) {
        match unwrap_parens_and_not(expr) {
            Expr::Binary(bin) if is_bool_binop(bin.op) => {
                self.visit_bool_leaves(&bin.left);
                self.visit_bool_leaves(&bin.right);
            }
            leaf => self.visit_expr(leaf),
        }
    }

    fn check_macro(&mut self, mac: &Macro) {
        if let Some(seg) = mac.path.segments.last() {
            let ident = seg.ident.to_string();
            if is_forbidden_macro(&ident) {
                self.push(mac.span(), ViolationKind::ForbiddenMacro { name: ident });
            }
        }
    }
}

impl<'ast> Visit<'ast> for AstMcdcVisitor {
    fn visit_item_mod(&mut self, node: &'ast ItemMod) {
        if has_test_attr(&node.attrs) {
            return;
        }
        self.check_attrs(&node.attrs);
        visit::visit_item_mod(self, node);
    }

    fn visit_item_fn(&mut self, node: &'ast ItemFn) {
        if has_test_attr(&node.attrs) {
            return;
        }
        self.check_attrs(&node.attrs);
        visit::visit_item_fn(self, node);
    }

    fn visit_item_impl(&mut self, node: &'ast ItemImpl) {
        if has_test_attr(&node.attrs) {
            return;
        }
        self.check_attrs(&node.attrs);
        visit::visit_item_impl(self, node);
    }

    fn visit_item_struct(&mut self, node: &'ast ItemStruct) {
        if has_test_attr(&node.attrs) {
            return;
        }
        self.check_attrs(&node.attrs);
        visit::visit_item_struct(self, node);
    }

    fn visit_item_enum(&mut self, node: &'ast ItemEnum) {
        if has_test_attr(&node.attrs) {
            return;
        }
        self.check_attrs(&node.attrs);
        visit::visit_item_enum(self, node);
    }

    fn visit_item_trait(&mut self, node: &'ast ItemTrait) {
        if has_test_attr(&node.attrs) {
            return;
        }
        self.check_attrs(&node.attrs);
        visit::visit_item_trait(self, node);
    }

    fn visit_item_const(&mut self, node: &'ast ItemConst) {
        if has_test_attr(&node.attrs) {
            return;
        }
        self.check_attrs(&node.attrs);
        visit::visit_item_const(self, node);
    }

    fn visit_item_static(&mut self, node: &'ast ItemStatic) {
        if has_test_attr(&node.attrs) {
            return;
        }
        self.check_attrs(&node.attrs);
        visit::visit_item_static(self, node);
    }

    fn visit_item_type(&mut self, node: &'ast ItemType) {
        if has_test_attr(&node.attrs) {
            return;
        }
        self.check_attrs(&node.attrs);
        visit::visit_item_type(self, node);
    }

    fn visit_item_use(&mut self, node: &'ast ItemUse) {
        if has_test_attr(&node.attrs) {
            return;
        }
        self.check_attrs(&node.attrs);
        visit::visit_item_use(self, node);
    }

    fn visit_item_macro(&mut self, node: &'ast ItemMacro) {
        if has_test_attr(&node.attrs) {
            return;
        }
        self.check_attrs(&node.attrs);
        self.check_macro(&node.mac);
        visit::visit_item_macro(self, node);
    }

    fn visit_impl_item_fn(&mut self, node: &'ast ImplItemFn) {
        if has_test_attr(&node.attrs) {
            return;
        }
        self.check_attrs(&node.attrs);
        visit::visit_impl_item_fn(self, node);
    }

    fn visit_trait_item_fn(&mut self, node: &'ast TraitItemFn) {
        if has_test_attr(&node.attrs) {
            return;
        }
        self.check_attrs(&node.attrs);
        visit::visit_trait_item_fn(self, node);
    }

    fn visit_stmt(&mut self, node: &'ast Stmt) {
        match node {
            Stmt::Local(local) => {
                if has_test_attr(&local.attrs) {
                    return;
                }
                self.check_attrs(&local.attrs);
            }
            Stmt::Item(Item::Mod(m)) if has_test_attr(&m.attrs) => return,
            Stmt::Item(Item::Fn(f)) if has_test_attr(&f.attrs) => return,
            Stmt::Expr(_, _) => {}
            Stmt::Macro(mac) => {
                if has_test_attr(&mac.attrs) {
                    return;
                }
                self.check_attrs(&mac.attrs);
                self.check_macro(&mac.mac);
            }
            _ => {}
        }
        visit::visit_stmt(self, node);
    }

    fn visit_arm(&mut self, node: &'ast Arm) {
        self.check_attrs(&node.attrs);
        if let Some((_, guard)) = &node.guard {
            self.check_bool_decision(guard);
        }
        self.visit_pat(&node.pat);
        self.visit_expr(&node.body);
    }

    fn visit_expr_if(&mut self, node: &'ast ExprIf) {
        self.check_attrs(&node.attrs);
        self.check_bool_decision(&node.cond);
        self.visit_block(&node.then_branch);
        if let Some((_, else_branch)) = &node.else_branch {
            self.visit_expr(else_branch);
        }
    }

    fn visit_expr_while(&mut self, node: &'ast ExprWhile) {
        self.check_attrs(&node.attrs);
        self.check_bool_decision(&node.cond);
        self.visit_block(&node.body);
    }

    fn visit_expr(&mut self, node: &'ast Expr) {
        match node {
            Expr::If(expr_if) => self.visit_expr_if(expr_if),
            Expr::While(expr_while) => self.visit_expr_while(expr_while),
            Expr::Binary(bin) if is_bool_binop(bin.op) => {
                self.check_attrs(&bin.attrs);
                self.check_bool_decision(node);
            }
            Expr::MethodCall(call) => {
                self.check_attrs(&call.attrs);
                let method = call.method.to_string();
                if is_forbidden_method(&method) {
                    self.push(
                        call.method.span(),
                        ViolationKind::ForbiddenMethodCall { method },
                    );
                }
                visit::visit_expr_method_call(self, call);
            }
            Expr::Macro(mac) => {
                self.check_attrs(&mac.attrs);
                self.check_macro(&mac.mac);
                visit::visit_expr_macro(self, mac);
            }
            Expr::Index(idx) => {
                self.check_attrs(&idx.attrs);
                self.push(idx.span(), ViolationKind::UncheckedIndexing);
                visit::visit_expr_index(self, idx);
            }
            _ => visit::visit_expr(self, node),
        }
    }
}

fn unwrap_parens_and_not(mut expr: &Expr) -> &Expr {
    loop {
        match expr {
            Expr::Paren(p) => expr = &p.expr,
            Expr::Group(g) => expr = &g.expr,
            Expr::Unary(u) if matches!(u.op, UnOp::Not(_)) => expr = &u.expr,
            _ => return expr,
        }
    }
}

fn count_atomic_conditions(expr: &Expr) -> usize {
    match unwrap_parens_and_not(expr) {
        Expr::Binary(bin) if is_bool_binop(bin.op) => {
            count_atomic_conditions(&bin.left) + count_atomic_conditions(&bin.right)
        }
        _ => 1,
    }
}

fn is_bool_binop(op: BinOp) -> bool {
    matches!(op, BinOp::And(_) | BinOp::Or(_))
}

fn is_forbidden_method(method: &str) -> bool {
    matches!(method, "unwrap" | "expect" | "unwrap_err" | "expect_err")
}

fn is_forbidden_macro(name: &str) -> bool {
    matches!(
        name,
        "panic"
            | "todo"
            | "unimplemented"
            | "unreachable"
            | "assert"
            | "assert_eq"
            | "assert_ne"
            | "debug_assert"
            | "debug_assert_eq"
            | "debug_assert_ne"
    )
}

fn has_test_attr(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        if attr.path().is_ident("test") {
            return true;
        }
        if attr.path().is_ident("cfg") {
            if let Meta::List(list) = &attr.meta {
                return cfg_tokens_enable_test(list);
            }
        }
        false
    })
}

fn cfg_tokens_enable_test(list: &syn::MetaList) -> bool {
    let mut found_test = false;
    let _ = list.parse_nested_meta(|meta| {
        if meta.path.is_ident("test") {
            found_test = true;
        } else if meta.path.is_ident("all") || meta.path.is_ident("any") {
            let _ = meta.parse_nested_meta(|inner| {
                if inner.path.is_ident("test") {
                    found_test = true;
                }
                Ok(())
            });
        }
        Ok(())
    });
    found_test
}

fn forbidden_coverage_attr_name(attr: &Attribute) -> Option<String> {
    if attr.path().is_ident("coverage") {
        if let Meta::List(list) = &attr.meta {
            let mut is_off = false;
            let _ = list.parse_nested_meta(|meta| {
                if meta.path.is_ident("off") {
                    is_off = true;
                }
                Ok(())
            });
            if is_off {
                return Some("coverage(off)".to_string());
            }
        }
    } else if attr.path().is_ident("no_coverage") {
        return Some("no_coverage".to_string());
    } else if attr.path().is_ident("cfg_attr") {
        if let Meta::List(list) = &attr.meta {
            let tokens_str = list.tokens.to_string();
            let compact: String = tokens_str.chars().filter(|c| !c.is_whitespace()).collect();
            if compact.contains("coverage(off)") {
                return Some("cfg_attr(..., coverage(off))".to_string());
            }
            if compact.contains("no_coverage") {
                return Some("cfg_attr(..., no_coverage)".to_string());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(src: &str) -> Vec<Violation> {
        check_source_str(Path::new("fixture.rs"), src).unwrap()
    }

    #[test]
    fn allows_valid_two_condition_decisions_and_safe_indexing() {
        let src = r#"
            pub fn check(a: bool, b: bool, xs: &[u8]) -> Option<u8> {
                if a && b {
                    return xs.get(0).copied();
                }
                if !a || b {
                    let ok = a && !b;
                    if ok {
                        return Some(1);
                    }
                }
                while a || b {
                    match xs.len() {
                        n if n > 0 && a => break,
                        _ => break,
                    }
                }
                None
            }
        "#;
        let v = check(src);
        assert!(v.is_empty(), "expected no violations, got: {v:?}");
    }

    #[test]
    fn skips_cfg_test_and_test_functions() {
        let src = r#"
            pub fn ok(a: bool, b: bool) -> bool { a && b }

            #[cfg(test)]
            #[coverage(off)]
            mod tests {
                #[test]
                fn complex_allowed_in_tests() {
                    let x = Some(1).unwrap();
                    assert!(x == 1 && true && true);
                    panic!("allowed in tests");
                }
            }

            #[test]
            fn standalone_test_ignored() {
                let arr = [1, 2];
                let _ = arr[0];
                assert_eq!(arr[0], 1);
            }
        "#;
        let v = check(src);
        assert!(
            v.is_empty(),
            "expected test items to be skipped, got: {v:?}"
        );
    }

    #[test]
    fn rejects_three_condition_if_while_guard_and_assignment() {
        let src = "\
pub fn f(a: bool, b: bool, c: bool) -> bool {
    if (a && b) || c { return true; }
    while a && b && c { break; }
    let x = a || !b || c;
    match x {
        true if a && b && c => true,
        _ => false,
    }
}
";
        let v = check(src);
        assert_eq!(v.len(), 4, "got violations: {v:?}");
        assert_eq!(v[0].line, 2);
        assert_eq!(v[0].kind, ViolationKind::TooManyBoolConditions { count: 3 });
        assert_eq!(v[1].line, 3);
        assert_eq!(v[1].kind, ViolationKind::TooManyBoolConditions { count: 3 });
        assert_eq!(v[2].line, 4);
        assert_eq!(v[2].kind, ViolationKind::TooManyBoolConditions { count: 3 });
        assert_eq!(v[3].line, 6);
        assert_eq!(v[3].kind, ViolationKind::TooManyBoolConditions { count: 3 });
        assert!(v[0].to_string().starts_with("fixture.rs:2:"));
    }

    #[test]
    fn rejects_negated_compound_with_three_conditions() {
        let src = "pub fn f(a: bool, b: bool, c: bool) -> bool { !(a && b) && c }\n";
        let v = check(src);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].kind, ViolationKind::TooManyBoolConditions { count: 3 });
    }

    #[test]
    fn rejects_unwrap_expect_panics_indexing_and_coverage_off() {
        let src = "\
#[coverage(off)]
pub fn bad(opt: Option<u8>, xs: &[u8]) -> u8 {
    let a = opt.unwrap();
    let b = opt.expect(\"nope\");
    let c = xs[0];
    if a == 0 {
        panic!(\"boom\");
    }
    if b == 1 {
        todo!();
    }
    if c == 2 {
        unreachable!();
    }
    a
}
";
        let v = check(src);
        let kinds: Vec<_> = v.iter().map(|x| &x.kind).collect();
        assert!(kinds.contains(&&ViolationKind::ForbiddenCoverageAttr {
            attr: "coverage(off)".to_string()
        }));
        assert!(kinds.contains(&&ViolationKind::ForbiddenMethodCall {
            method: "unwrap".to_string()
        }));
        assert!(kinds.contains(&&ViolationKind::ForbiddenMethodCall {
            method: "expect".to_string()
        }));
        assert!(kinds.contains(&&ViolationKind::UncheckedIndexing));
        assert!(kinds.contains(&&ViolationKind::ForbiddenMacro {
            name: "panic".to_string()
        }));
        assert!(kinds.contains(&&ViolationKind::ForbiddenMacro {
            name: "todo".to_string()
        }));
        assert!(kinds.contains(&&ViolationKind::ForbiddenMacro {
            name: "unreachable".to_string()
        }));
        assert_eq!(v.len(), 7, "got: {v:?}");
    }

    #[test]
    fn rejects_cfg_attr_coverage_off_in_non_test_code() {
        let src = "#[cfg_attr(coverage_nightly, coverage(off))]\npub fn f() {}\n";
        let v = check(src);
        assert_eq!(v.len(), 1);
        assert_eq!(
            v[0].kind,
            ViolationKind::ForbiddenCoverageAttr {
                attr: "cfg_attr(..., coverage(off))".to_string()
            }
        );
    }

    #[test]
    fn workspace_core_crates_pass_ast_check() {
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let root = manifest_dir.parent().unwrap();
        assert!(run_ast_check(root, CORE_CRATES).is_ok());
    }
}
