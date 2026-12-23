"""Round 233 — AUDIT #681-#683: three exported translation helpers were not
total, so junk input raised instead of degrading.

The module's ethos (AUDIT #564, #591, #593): an exported helper in
``wiwi/ir/translation.py`` is total — any input yields its documented
result, never an unhandled exception — because the guard belongs where it
closes the class for every present and future caller, not one codec at a
time. A hostile-input sweep over the module found three helpers that still
raised:

- ``check_output_cap`` — a non-integer cap raised ``TypeError`` from the
  comparison (an unhandled 500), where every documented failure of the
  helper is a ``ValueError`` the surfaces render as a dialect-correct 400
  naming the field.
- ``inclusive_prompt`` / ``exclusive_prompt`` — a typed-wrong usage
  counter raised ``TypeError`` from the arithmetic mid-encode.
- ``drop_malformed`` — a non-dict ``extras`` raised
  ``AttributeError`` on ``.items()``; a non-mapping table raised on
  ``.get``; a non-callable table entry raised ``TypeError`` on call.

All three are latent today (every live caller pre-coerces), the same class
#591/#593 closed for the siblings. The guards change no wire behaviour: the
Round 213 re-base contracts and the Round 218 drop/keep contract are
re-pinned here unchanged.
"""

import pytest

from wiwi.ir import translation as tr

# Every spelling a malformed body or a mis-wired internal caller can put in
# a field the helper types int/bool/str. ``float("nan")``/``float("inf")``
# included: the range check's comparisons silently accepted them before.
JUNK = [None, [], {}, [1], {"a": 1}, True, False, 1.5, float("nan"),
        float("inf"), "s", "50", b"b", object()]

# The subset that is neither a dict nor a Mapping.
NON_CONTAINER = [None, [], [1], True, False, 1.5, float("nan"),
                 float("inf"), "s", "50", b"b", 0, 7, object()]


# ---------------------------------------------------------------------------
# check_output_cap (AUDIT #681)
# ---------------------------------------------------------------------------

@pytest.mark.parametrize("value,expected", [(None, None), (0, 0), (16, 16)])
def test_check_output_cap_passes_unset_zero_and_ints(value, expected):
    """``0`` stays a real cap (the Anthropic pre-warm signal, Round 198)."""
    assert tr.check_output_cap(value, "max_tokens") == expected


@pytest.mark.parametrize("value", [v for v in JUNK if v is not None])
def test_check_output_cap_typed_wrong_is_a_valueerror(value):
    """Never a ``TypeError`` (an unhandled 500) and never a silent
    None-drop (that would uncap the completion, AUDIT #629): a typed-wrong
    cap is a ``ValueError`` naming the field, which the surfaces render as
    a dialect-correct 400."""
    with pytest.raises(ValueError, match="'max_tokens'"):
        tr.check_output_cap(value, "max_tokens")


def test_check_output_cap_widens_an_integral_float():
    """``ir.coerce_int``'s house rule (``wire_int``): ``5.0`` is an integer,
    ``5.5`` is not."""
    assert tr.check_output_cap(16.0, "max_tokens") == 16
    with pytest.raises(ValueError, match="'max_tokens'"):
        tr.check_output_cap(1.5, "max_tokens")


def test_wire_output_cap_still_none_drops_malformed_input():
    """The wire-facing wrapper coerces first, so a malformed body value
    stays unset (Round 218); only a resolved integer reaches the range
    check's ``ValueError`` path."""
    for value in JUNK:
        assert tr.wire_output_cap(value, "max_tokens") is None


# ---------------------------------------------------------------------------
# inclusive_prompt / exclusive_prompt (AUDIT #682)
# ---------------------------------------------------------------------------

@pytest.mark.parametrize("value", JUNK)
def test_usage_rebase_never_raises_on_a_junk_count(value):
    """The helpers run in every codec's usage encode, sync and stream: junk
    in either counter must yield an int, never a mid-encode crash."""
    for flag in (None, True, False):
        assert isinstance(tr.inclusive_prompt(value, 100, flag), int)
        assert isinstance(tr.inclusive_prompt(120, value, flag), int)
        assert isinstance(tr.exclusive_prompt(value, 100, flag), int)
        assert isinstance(tr.exclusive_prompt(120, value, flag), int)


def test_junk_count_degrades_to_zero_the_adapter_rule():
    """The adapters' ``_token_count`` rule (AUDIT #194): a typed-wrong
    counter is 0. A re-base must not resurrect junk as a number."""
    assert tr.inclusive_prompt(None, 100, False) == 100
    assert tr.inclusive_prompt(120, None, False) == 120
    assert tr.exclusive_prompt(120, None, True) == 120
    assert tr.inclusive_prompt("x", "y", None) == 0
    assert tr.exclusive_prompt("x", "y", None) == 0


def test_usage_rebase_math_is_unchanged_for_real_counts():
    """Round 213's contracts: each convention re-bases, an unknown
    convention is verbatim."""
    assert tr.inclusive_prompt(120, 100, True) == 120
    assert tr.inclusive_prompt(120, 100, False) == 220
    assert tr.inclusive_prompt(120, 100, None) == 120
    assert tr.exclusive_prompt(120, 100, True) == 20
    assert tr.exclusive_prompt(120, 100, False) == 120
    assert tr.exclusive_prompt(120, 100, None) == 120


# ---------------------------------------------------------------------------
# drop_malformed (AUDIT #683)
# ---------------------------------------------------------------------------

@pytest.mark.parametrize("extras", NON_CONTAINER)
@pytest.mark.parametrize("typed", NON_CONTAINER)
def test_drop_malformed_is_total_on_hostile_arguments(extras, typed):
    """A mis-wired caller (non-dict extras, junk table) must not 500."""
    tr.drop_malformed(extras, typed)


def test_drop_malformed_non_dict_extras_has_no_entries_to_keep():
    assert tr.drop_malformed(0, {"user": tr.wire_str}) == {}
    assert tr.drop_malformed(None, {"user": tr.wire_str}) == {}


def test_drop_malformed_unusable_table_keeps_every_key():
    """An unusable table means no predicate for any key — the same
    conservative reading ``carry_extras`` gives an unusable denylist
    (#593): losing an unmodelled body key is the defect this family exists
    to prevent."""
    extras = {"user": "u-1", "store": "zzqx"}
    for typed in (None, [], "s", 5, True, object()):
        assert tr.drop_malformed(extras, typed) == extras


def test_drop_malformed_non_callable_table_entry_is_no_predicate():
    """A junk table value must not be called; the key it names is kept,
    the docstring's own rule for a key with no predicate."""
    assert tr.drop_malformed({"user": 7}, {"user": 5}) == {"user": 7}


def test_drop_malformed_ignores_non_string_keys():
    """A non-str key has no table entry (Round 218's guard) and stays that
    way under the new table guard."""
    out = tr.drop_malformed({1: "x", "user": 7}, {"user": tr.wire_str})
    assert out == {1: "x"}


def test_drop_malformed_contract_is_unchanged():
    """Round 218's contract: typed-wrong dropped, well-typed and unlisted
    carried."""
    extras = {"user": "u-1", "frequency_penalty": "zzqx",
              "logit_bias": {"50256": -100}, "zz_future": {"a": [1]}}
    out = tr.drop_malformed(extras, {
        "user": tr.wire_str, "frequency_penalty": tr.wire_number,
        "logit_bias": tr.wire_number_map})
    assert out == {"user": "u-1", "logit_bias": {"50256": -100},
                   "zz_future": {"a": [1]}}

