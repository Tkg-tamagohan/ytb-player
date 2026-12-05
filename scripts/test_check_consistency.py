#!/usr/bin/env python3
"""Unit tests for check_consistency.py. Output is ASCII-only for cp932 hosts."""

from __future__ import annotations

import importlib.util
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

SCRIPT_PATH = Path(__file__).resolve().with_name("check_consistency.py")
SPEC = importlib.util.spec_from_file_location("check_consistency", SCRIPT_PATH)
if SPEC is None or SPEC.loader is None:
    raise RuntimeError("failed to load check_consistency.py")
check_consistency = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(check_consistency)


class StripCfgTestTests(unittest.TestCase):
    def test_mid_file_cfg_test_fn_keeps_following_production_code(self) -> None:
        source = """use crate::model::A;
fn before() { crate::error::before(); }
#[cfg(test)]
fn test_helper() {
    let text = "}";
    crate::session::test_only();
}
fn after() { crate::error::after(); }
"""
        stripped = check_consistency.strip_cfg_test(source)
        self.assertIn("fn before()", stripped)
        self.assertIn("fn after()", stripped)
        self.assertNotIn("test_helper", stripped)
        self.assertNotIn("test_only", stripped)

    def test_cfg_all_test_windows_removes_only_attributed_item(self) -> None:
        source = """#[cfg(all(test, windows))]
mod windows_tests {
    fn nested() { crate::session::ignored(); }
}
fn production() { crate::error::used(); }
"""
        stripped = check_consistency.strip_cfg_test(source)
        self.assertNotIn("windows_tests", stripped)
        self.assertIn("fn production()", stripped)

    def test_cfg_test_semicolon_item_is_removed(self) -> None:
        source = "#[cfg(test)]\nmod tests;\nfn production() {}\n"
        stripped = check_consistency.strip_cfg_test(source)
        self.assertNotIn("mod tests", stripped)
        self.assertIn("fn production()", stripped)

    def test_literals_and_comments_do_not_end_cfg_item(self) -> None:
        source = r'''#[cfg(test)]
fn test_helper() {
    let a = "}";
    let b = r#" } ; "#;
    let c = '}';
    // }
    /* { ; */
}
fn production() {}
'''
        stripped = check_consistency.strip_cfg_test(source)
        self.assertNotIn("test_helper", stripped)
        self.assertIn("fn production()", stripped)

    def test_lifetimes_are_not_character_literals(self) -> None:
        masked = check_consistency.mask_rust_noncode("fn f<'a>(x: &'a str) -> &'a str { x }")
        self.assertIn("fn f", masked)
        self.assertIn("str", masked)

    def test_escaped_quote_and_array_signature_cfg_item_is_removed(self) -> None:
        source = r"""#[cfg(test)]
fn test_helper(buf: [u8; 4]) -> [u8; 4] {
    let quote = '\'';
    if matches!(quote, '\'' | '}') {}
    crate::session::test_only();
    buf
}
fn production() {}
"""
        stripped = check_consistency.strip_cfg_test(source)
        self.assertNotIn("test_helper", stripped)
        self.assertNotIn("test_only", stripped)
        self.assertIn("fn production()", stripped)

    def test_cfg_test_use_and_const_items_are_removed_to_semicolon(self) -> None:
        source = """#[cfg(test)]
use crate::session::{TestOnly, helper as renamed};
#[cfg(test)]
const TEST_CONFIG: Config = Config { enabled: true };
fn production() {}
"""
        stripped = check_consistency.strip_cfg_test(source)
        self.assertNotIn("TestOnly", stripped)
        self.assertNotIn("TEST_CONFIG", stripped)
        self.assertIn("fn production()", stripped)


class DependencyCheckTests(unittest.TestCase):
    def run_check(
        self,
        files: dict[str, str],
        upper: set[str],
        domain: set[str],
        shared: set[str],
    ) -> list[str]:
        with tempfile.TemporaryDirectory() as temp:
            src = Path(temp) / "src"
            src.mkdir()
            for name, text in files.items():
                (src / name).write_text(text, encoding="utf-8")
            with (
                patch.object(check_consistency, "SRC", src),
                patch.object(check_consistency, "UPPER", upper),
                patch.object(check_consistency, "DOMAIN", domain),
                patch.object(check_consistency, "SHARED", shared),
            ):
                return check_consistency.check_layers_and_cycles()

    def test_domain_to_upper_reverse_dependency_is_detected(self) -> None:
        errors = self.run_check(
            {
                "upper.rs": "pub fn upper() {}\n",
                "domain.rs": "use crate::upper::upper;\n",
            },
            {"upper"},
            {"domain"},
            set(),
        )
        self.assertTrue(any("domain module 'domain' must not depend on upper 'upper'" in error for error in errors), errors)

    def test_same_layer_cycle_is_detected(self) -> None:
        errors = self.run_check(
            {
                "domain_a.rs": "use crate::domain_b::b;\n",
                "domain_b.rs": "use crate::domain_a::a;\n",
            },
            set(),
            {"domain_a", "domain_b"},
            set(),
        )
        self.assertTrue(any("module dependency cycle:" in error for error in errors), errors)

    def test_unclassified_module_is_detected(self) -> None:
        errors = self.run_check(
            {
                "model.rs": "pub struct Model;\n",
                "new_module.rs": "pub struct NewModule;\n",
            },
            set(),
            set(),
            {"model"},
        )
        self.assertTrue(any("unclassified modules found in src/: new_module" in error for error in errors), errors)

    def test_missing_classified_module_is_detected(self) -> None:
        errors = self.run_check(
            {"model.rs": "pub struct Model;\n"},
            set(),
            set(),
            {"model", "ringbuf"},
        )
        self.assertTrue(any("classified modules missing from src/: ringbuf" in error for error in errors), errors)

    def test_ytb_player_and_super_refs_are_extracted(self) -> None:
        errors = self.run_check(
            {
                "upper.rs": "use ytb_player::domain::b;\n",
                "domain.rs": "use super::upper::a;\n",
            },
            {"upper"},
            {"domain"},
            set(),
        )
        self.assertTrue(any("domain module 'domain' must not depend on upper 'upper'" in error for error in errors), errors)

    def test_cfg_test_contents_do_not_create_dependency_edges(self) -> None:
        errors = self.run_check(
            {
                "upper.rs": "pub fn upper() {}\n",
                "domain.rs": "#[cfg(test)]\nmod tests {\nuse crate::upper::upper;\n}\nfn production() {}\n",
            },
            {"upper"},
            {"domain"},
            set(),
        )
        self.assertFalse(any("must not depend" in error for error in errors), errors)

    def test_cfg_any_windows_test_contents_create_dependency_edges(self) -> None:
        errors = self.run_check(
            {
                "upper.rs": "pub fn upper() {}\n",
                "domain.rs": "#[cfg(any(windows, test))]\nfn platform_helper() {\nuse crate::upper::upper;\n}\n",
            },
            {"upper"},
            {"domain"},
            set(),
        )
        self.assertTrue(any("domain module 'domain' must not depend on upper 'upper'" in error for error in errors), errors)

    def test_braced_crate_use_refs_are_extracted(self) -> None:
        errors = self.run_check(
            {
                "upper.rs": "pub fn upper() {}\n",
                "domain.rs": "use crate::{model::Model, upper::upper};\n",
                "model.rs": "pub struct Model;\n",
            },
            {"upper"},
            {"domain"},
            {"model"},
        )
        self.assertTrue(any("domain module 'domain' must not depend on upper 'upper'" in error for error in errors), errors)

    def test_nested_braced_super_use_refs_are_extracted(self) -> None:
        errors = self.run_check(
            {
                "upper.rs": "pub fn upper() {}\n",
                "domain.rs": "use super::{model::{Model, Other}, upper::upper};\n",
                "model.rs": "pub struct Model;\n",
            },
            {"upper"},
            {"domain"},
            {"model"},
        )
        self.assertTrue(any("domain module 'domain' must not depend on upper 'upper'" in error for error in errors), errors)


if __name__ == "__main__":
    unittest.main()
