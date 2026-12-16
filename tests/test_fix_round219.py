"""AUDIT #630 — the import rule is enforced, not just documented.

``wiwi/core/gateway.py`` had grown a function-local import of
``wiwi.providers.opencode_adapter.route_for_model`` (the Messages-route
check inside `_speaks_messages`) and `wiwi/logging_core/db_sink.py` a
second copy of the same import — provider-specific imports invisible to
any module-header scan. The Messages-route predicate now lives on the
adapter contract (`ProviderAdapter.speaks_messages`, dispatched by
`providers.registry.speaks_messages`); this round is the tripwire:

- the AST sweep fails on any `wiwi.wire*` or `wiwi.providers.<concrete>`
  import inside the ruled packages, at ANY nesting depth — module,
  function, or conditional — with relative imports resolved;
- the truth table pins the predicate's per-model answer (the wire shape,
  not the provider type — AUDIT #158/#227) and its totality over the
  persisted rows db_sink re-prices;
- the parity check demands every adapter state its answer explicitly, so
  a future adapter cannot silently fall back to a provider-type guess.
"""

import ast
from pathlib import Path

import pytest

import wiwi

# The packages CLAUDE.md's Import Rules scope: no wire module and no
# concrete provider module may be imported from any of them.
_RULED_PACKAGES = ("core", "router", "auth", "streaming", "cache", "cost",
                   "logging_core", "ir")

# The only `wiwi.providers` submodules the rule allows: generic contracts.
_ALLOWED_PROVIDER_MODULES = {"base", "registry"}

_WIWI_ROOT = Path(wiwi.__file__).resolve().parent


def _banned_imports(path: Path) -> list[str]:
    """Banned imports in one module, as `file:line: import module` strings.

    Walks the whole AST — the original violation (AUDIT #630) was a
    function-local import, invisible to a module-header grep — and
    resolves relative imports, so `from ..providers import x` cannot
    smuggle a concrete adapter either.
    """
    pkg_parts = ["wiwi", *path.relative_to(_WIWI_ROOT).parts[:-1]]
    found: list[str] = []
    for node in ast.walk(ast.parse(path.read_text(encoding="utf-8"))):
        entries: list[tuple[str, list[str]]] = []
        if isinstance(node, ast.Import):
            entries = [(alias.name, []) for alias in node.names]
        elif isinstance(node, ast.ImportFrom):
            if node.level:
                base = pkg_parts[: len(pkg_parts) - (node.level - 1)]
                if node.module:
                    stem = ".".join([*base, *node.module.split(".")])
                else:
                    stem = ".".join(base)
            else:
                stem = node.module or ""
            entries = [(stem, [alias.name for alias in node.names])]
        descs: list[str] = []
        for module, names in entries:
            if module == "wiwi.wire" or module.startswith("wiwi.wire."):
                descs.append(f"{module} (wire codec)")
            elif module == "wiwi.providers":
                descs += [f"wiwi.providers.{n} (provider module)"
                          for n in names
                          if n.split(".")[0] not in _ALLOWED_PROVIDER_MODULES]
            elif (module.startswith("wiwi.providers.")
                  and module.split(".")[2] not in _ALLOWED_PROVIDER_MODULES):
                descs.append(f"{module} (concrete provider module)")
        found += [f"{path.relative_to(_WIWI_ROOT)}:{node.lineno}: import {d}"
                  for d in descs]
    return found


def test_ruled_packages_import_no_wire_or_concrete_provider_module():
    """AUDIT #630 — no ruled package imports a wire codec or concrete
    provider module, at any nesting depth."""
    offenders: list[str] = []
    for pkg in _RULED_PACKAGES:
        for path in sorted((_WIWI_ROOT / pkg).rglob("*.py")):
            offenders += _banned_imports(path)
    assert offenders == []


@pytest.mark.parametrize(("provider_type", "model_id", "expected"), [
    # The Messages dialect is Anthropic's native wire: every model answers True.
    ("anthropic", "claude-3-5-sonnet", True),
    # Zen is multi-protocol: only the Messages route speaks it (round 148's
    # table; qwen3-coder is deprecated upstream and falls through to chat).
    ("opencode", "claude-sonnet-5", True),
    ("opencode", "qwen3.7-max", True),
    ("opencode", "qwen3-coder", False),
    ("opencode", "mimo-v2.5-free", False),
    # OpenAI-shaped wires never speak Messages.
    ("openai", "gpt-4o", False),
    ("openrouter", "stealth/ox-alpha", False),
    # Total over persisted rows (db_sink re-prices old attempts): a row
    # naming no provider, or an unknown one, must not raise.
    ("", "", False),
    ("nonexistent", "m", False),
])
def test_registry_speaks_messages_follows_wire_shape(provider_type, model_id,
                                                     expected):
    """AUDIT #630 — the predicate answers per the wire shape, not the type."""
    from wiwi.providers.registry import speaks_messages

    assert speaks_messages(provider_type, model_id) is expected


def test_every_adapter_states_its_messages_answer():
    """AUDIT #630 — `speaks_messages` is explicit on every adapter.

    A missing override would answer AttributeError on the first
    `Gateway._headers` call instead of failing here — and a silent
    getattr default would revive the provider-type equality guess that
    AUDIT #158/#227 exist to prevent.
    """
    from wiwi.config import PROVIDER_TYPES
    from wiwi.providers.registry import get_adapter

    missing = [p for p in PROVIDER_TYPES
               if not callable(getattr(get_adapter(p), "speaks_messages", None))]
    assert missing == []
