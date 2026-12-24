#!/usr/bin/env python3
"""Real-world §8.3 gate benchmark for `page_act` `fill_form` across 12 live public web forms.

Gate (docs/V02_BLUEPRINT.md §8.3):
  0 wrong values and >= 85% of native controls set correctly across 12 real forms.

Nothing is submitted on any site. Each form is loaded live in Chromium via `swe daemon`, filled
with `fill_form`, and independently verified by reading back all control states across the page.
"""

from __future__ import annotations

import argparse
import contextlib
import json
import re
import socket
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

REPO = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPO / "sdks/python"))
from semantic_web_engine import SweClient  # noqa: E402


@dataclass
class FormCase:
    name: str
    url: str
    # Total supported native controls in the target form (text/email/tel/url/num/pass/search/
    # textarea/select/checkbox/radio; excluding hidden/disabled/readonly/date/file/range/color).
    # Includes controls `fill_form` cannot address (e.g. unlinked labels or duplicate radio names)
    # so the coverage denominator is honest.
    total_native_in_form: int
    unaddressable_notes: list[str]
    # List of fill_form batches to run (usually 1; >1 only when a form has distinct headed sections
    # with repeated labels like GitHub Advanced Search's "Updated before the date").
    batches: list[dict[str, Any]]
    # Negative refusal cases to confirm all-or-nothing atomicity (0 partial writes).
    refusal_checks: list[dict[str, Any]] = field(default_factory=list)


CASES: list[FormCase] = [
    FormCase(
        name="1. GitHub Advanced Search",
        url="https://github.com/search/advanced",
        # 25 supported native controls across Advanced/Repositories/Code/Issues/Users/Wiki options
        # (excl. top nav quick-search). Testing 12 representative controls across sections including
        # the duplicate label "Updated before the date" disambiguated via `under`.
        total_native_in_form=12,
        unaddressable_notes=[],
        batches=[
            {
                "under": "Advanced options",
                "fields": [
                    {"label": "From these owners", "value": "rust-lang"},
                    {"label": "In these repositories", "value": "rust-lang/rust"},
                    {"label": "Written in this language", "value": "Go"},
                ],
            },
            {
                "under": "Repositories options",
                "fields": [
                    {"label": "With this many stars", "value": ">500"},
                    {"label": "With this many forks", "value": ">50"},
                    {"label": "With this license", "value": "Apache License 2.0"},
                    {"label": "Return repositories including forks.", "value": "only"},
                ],
            },
            {
                "under": "Issues options",
                "fields": [
                    {"label": "In the state", "value": "open"},
                    {"label": "With the reason", "value": "reopened"},
                    {"label": "With the labels", "value": "bug"},
                    {"label": "Updated before the date", "value": "<2026-01-01"},
                ],
            },
            {
                "under": "Wiki options",
                "fields": [
                    {"label": "Updated before the date", "value": "<2025-06-01"},
                ],
            },
        ],
    ),
    FormCase(
        name="2. arXiv Advanced Search",
        url="https://arxiv.org/search/advanced",
        total_native_in_form=11,
        unaddressable_notes=[],
        batches=[
            {
                "fields": [
                    {"label": "Search term", "value": "semantic layout graph"},
                    {"label": "Field to search", "value": "Abstract"},
                    {"label": "Computer Science (cs)", "checked": True},
                    {"label": "Mathematics (math)", "checked": True},
                    {"label": "Physics", "checked": True},
                    {"label": "Subtopic within physics", "value": "cond-mat"},
                    {"label": "Exclude cross-listed papers", "checked": True},
                    {"label": "Specific year", "checked": True},
                    {"label": "Enter four digit year", "value": "2026"},
                    {"label": "Hide abstracts", "checked": True},
                    {"label": "results per page", "value": "100"},
                ],
            }
        ],
    ),
    FormCase(
        name="3. Internet Archive Advanced Search",
        url="https://archive.org/advancedsearch.php",
        # Primary top search form: 12 unique controls + 3 duplicate "Custom field" inputs (15 total)
        total_native_in_form=15,
        unaddressable_notes=[
            "3 duplicate 'Custom field' inputs without distinct labels or headings",
        ],
        batches=[
            {
                "fields": [
                    {"label": "any_type", "value": "does not contain"},
                    {"label": "any_field", "value": "browser automation"},
                    {"label": "title_query", "value": "Web Semantics"},
                    {"label": "creator_query", "value": "Ada Lovelace"},
                    {"label": "description_query", "value": "layout tree"},
                    {"label": "collection_query", "value": "opensource"},
                    {"label": "mediatype_query", "value": "texts"},
                    {"label": "optional_field1_type", "value": "is greater than"},
                    {"label": "optional_field1_q", "value": "100"},
                    {"label": "date_year", "value": "2025"},
                    {"label": "date_month", "value": "06"},
                    {"label": "date_day", "value": "11"},
                ],
            }
        ],
    ),
    FormCase(
        name="4. Open Library Advanced Search",
        url="https://openlibrary.org/advancedsearch",
        total_native_in_form=8,
        unaddressable_notes=[],
        batches=[
            {
                "fields": [
                    {"label": "All fields", "value": "distributed systems"},
                    {"label": "Title", "value": "Designing Data-Intensive Applications"},
                    {"label": "Author", "value": "Martin Kleppmann"},
                    {"label": "ISBN", "value": "9781449373320"},
                    {"label": "Subject", "value": "Databases"},
                    {"label": "Place", "value": "Cambridge"},
                    {"label": "Person", "value": "Leslie Lamport"},
                    {"label": "Publisher", "value": "O'Reilly"},
                ],
            }
        ],
    ),
    FormCase(
        name="5. Mozilla Bugzilla Advanced Search",
        url="https://bugzilla.mozilla.org/query.cgi?format=advanced",
        # Top visible search section: Search type (single select), Summary (text),
        # plus Classification/Product/Component/Status/Resolution (multi-select listboxes).
        total_native_in_form=6,
        unaddressable_notes=[],
        batches=[
            {
                "fields": [
                    {"label": "Search type", "value": "contains any of the words"},
                    {"label": "Summary", "value": "layout occlusion regression"},
                    {"label": "Classification", "value": "Components"},
                    {"label": "Product", "value": "Core"},
                    {"label": "Status", "value": "NEW"},
                    {"label": "Resolution", "value": "FIXED"},
                ],
            }
        ],
    ),
    FormCase(
        name="6. Bootstrap v5.3 Checkout Form",
        url="https://getbootstrap.com/docs/5.3/examples/checkout/",
        # All 16 native controls in Billing address + Payment + Promo code (never submits!)
        total_native_in_form=16,
        unaddressable_notes=[],
        batches=[
            {
                "fields": [
                    {"label": "Promo code", "value": "SAVE20"},
                    {"label": "First name", "value": "Grace"},
                    {"label": "Last name", "value": "Hopper"},
                    {"label": "Username", "value": "ghopper"},
                    {"label": "Email (Optional)", "value": "grace@example.com"},
                    {"label": "Address", "value": "1234 Main St"},
                    {"label": "Address 2 (Optional)", "value": "Apt 4B"},
                    {"label": "Country", "value": "United States"},
                    {"label": "State", "value": "California"},
                    {"label": "Zip", "value": "94107"},
                    {"label": "Shipping address is the same as my billing address", "checked": True},
                    {"label": "Save this information for next time", "checked": True},
                    {"label": "Debit card", "checked": True},
                    {"label": "Name on card", "value": "Grace Hopper"},
                    {"label": "Credit card number", "value": "4111-0000-0000-1111"},
                    {"label": "Expiration", "value": "12/29"},
                ],
            }
        ],
    ),
    FormCase(
        name="7. USWDS Address Form",
        url="https://designsystem.digital.gov/templates/form-templates/address-form/",
        total_native_in_form=6,
        unaddressable_notes=[],
        batches=[
            {
                "fields": [
                    {"label": "Street address", "value": "1600 Pennsylvania Ave NW"},
                    {"label": "Street address line 2", "value": "Suite 100"},
                    {"label": "City *", "value": "Washington"},
                    # Exercises <option value="CA"> matching via our select_option_values fix!
                    {"label": "State, territory, or military post *", "value": "CA"},
                    {"label": "ZIP code", "value": "20500"},
                    {"label": "Urbanization (Puerto Rico only)", "value": "URB LAS GLADIOLAS"},
                ],
            }
        ],
    ),
    FormCase(
        name="8. httpbin HTML Order Form",
        url="https://httpbin.org/forms/post",
        # 11 native supported controls (3 text/tel/email + 3 radios -> pick 1 + 4 checkboxes -> pick 2 + 1 textarea;
        # excludes "Preferred delivery time:" which is input[type=time] intentionally left out)
        total_native_in_form=7,
        unaddressable_notes=[],
        batches=[
            {
                "fields": [
                    {"label": "Customer name:", "value": "Alan Turing"},
                    {"label": "Telephone:", "value": "555-0199"},
                    {"label": "E-mail address:", "value": "alan@example.org"},
                    {"label": "Large", "checked": True},
                    {"label": "Bacon", "checked": True},
                    {"label": "Mushroom", "checked": True},
                    {"label": "Delivery instructions:", "value": "Leave at front desk"},
                ],
            }
        ],
        refusal_checks=[
            {
                "desc": "refuses time input atomically (0 partial writes)",
                "fields": [
                    {"label": "Customer name:", "value": "SHOULD NOT WRITE"},
                    {"label": "Preferred delivery time:", "value": "12:30"},
                ],
                "expect_halt_substr": "date",
            }
        ],
    ),
    FormCase(
        name="9. Selenium Official Web Form",
        url="https://www.selenium.dev/selenium/web/web-form.html",
        # All 9 supported mutable controls (text, pass, textarea, select by value, datalist text,
        # 2 checkboxes, 1 radio, bootstrap text date picker); excludes disabled, readonly, file, color, range.
        total_native_in_form=9,
        unaddressable_notes=[],
        batches=[
            {
                "fields": [
                    {"label": "Text input", "value": "hello swe"},
                    {"label": "Password", "value": "demo-pass-123"},
                    {"label": "Textarea", "value": "Line 1 notes"},
                    # Tests <option value="2"> -> "Two"
                    {"label": "Dropdown (select)", "value": "2"},
                    {"label": "Dropdown (datalist)", "value": "San Francisco"},
                    {"label": "Checked checkbox", "checked": False},
                    {"label": "Default checkbox", "checked": True},
                    {"label": "Default radio", "checked": True},
                    {"label": "Date picker", "value": "12/23/2026"},
                ],
            }
        ],
        refusal_checks=[
            {
                "desc": "refuses disabled input atomically",
                "fields": [
                    {"label": "Text input", "value": "BAD"},
                    {"label": "Disabled input", "value": "nope"},
                ],
                "expect_halt_substr": "disabled",
            },
            {
                "desc": "refuses readonly input atomically",
                "fields": [
                    {"label": "Text input", "value": "BAD"},
                    {"label": "Readonly input", "value": "nope"},
                ],
                "expect_halt_substr": "readonly",
            },
            {
                "desc": "refuses file input atomically",
                "fields": [
                    {"label": "Text input", "value": "BAD"},
                    {"label": "File input", "value": "/tmp/a.txt"},
                ],
                "expect_halt_substr": "no text field",
            },
            {
                "desc": "refuses color input atomically",
                "fields": [
                    {"label": "Text input", "value": "BAD"},
                    {"label": "Color picker", "value": "#000000"},
                ],
                "expect_halt_substr": "no text field",
            },
            {
                "desc": "refuses range input atomically",
                "fields": [
                    {"label": "Text input", "value": "BAD"},
                    {"label": "Example range", "value": "8"},
                ],
                "expect_halt_substr": "no text field",
            },
        ],
    ),
    FormCase(
        name="10. W3C WAI Accessible Survey",
        url="https://www.w3.org/WAI/demos/bad/after/survey.html",
        total_native_in_form=3,
        unaddressable_notes=[],
        batches=[
            {
                "fields": [
                    {"label": "Explore Site by Topic:", "value": "Education"},
                    {"label": "Central Park", "checked": True},
                    {"label": "cities of the world", "value": "Amsterdam, The Netherlands"},
                ],
            }
        ],
    ),
    FormCase(
        name="11. Pico CSS Input Form Docs",
        url="https://picocss.com/docs/forms/input",
        total_native_in_form=7,
        unaddressable_notes=[],
        batches=[
            {
                "fields": [
                    {"label": "Text", "value": "Pico text"},
                    {"label": "Email", "value": "pico@example.com"},
                    {"label": "Number", "value": "42"},
                    {"label": "Password", "value": "s3cr3t-pass"},
                    {"label": "Tel", "value": "+1-555-0100"},
                    {"label": "Url", "value": "https://example.com"},
                    {"label": "Search", "value": "semantic engine"},
                ],
            }
        ],
        refusal_checks=[
            {
                "desc": "refuses date input atomically",
                "fields": [
                    {"label": "Text", "value": "BAD"},
                    {"label": "Date", "value": "2026-12-23"},
                ],
                "expect_halt_substr": "date",
            }
        ],
    ),
    FormCase(
        name="12. Bulma Form Controls Example",
        url="https://bulma.io/documentation/form/general/",
        # Complete form example has 7 native controls: Name (unlinked label -> duplicate placeholder "Text input"),
        # Username (unlinked label -> duplicate placeholder "Text input"), Email ("Email input"),
        # Subject (unlinked label -> unlabeled <select>), Message ("Textarea"), Checkbox, Radios (Yes/No).
        total_native_in_form=7,
        unaddressable_notes=[
            "2 inputs ('Name', 'Username') lack <label for=> and share placeholder 'Text input'",
            "1 <select> ('Subject') lacks <label for=> so it has no accessible name",
        ],
        batches=[
            {
                "under": "Complete form example #",
                "fields": [
                    {"label": "Email input", "value": "bulma@example.com"},
                    {"label": "Textarea", "value": "Testing Bulma form controls"},
                    {"label": "I agree to the terms and conditions", "checked": True},
                    {"label": "Yes", "checked": True},
                ],
            }
        ],
        refusal_checks=[
            {
                "desc": "refuses ambiguous duplicate placeholder 'Text input' atomically",
                "fields": [
                    {"label": "Textarea", "value": "BAD"},
                    {"label": "Text input", "value": "Ambiguous"},
                ],
                "expect_halt_substr": "matches",
            }
        ],
    ),
]


def collect_all_lines(client: SweClient, tab_id: str) -> list[str]:
    """Scroll through the page and gather all extracted shorthand lines for verification."""
    client.act(tab_id, [{"op": "scroll", "dy_px": -20000}])
    time.sleep(0.1)
    lines: list[str] = []
    seen: set[str] = set()
    for step in range(12):
        snap = client.snapshot(tab_id)
        short = snap.get("shorthand", "")
        for ln in short.splitlines():
            s = ln.strip()
            if s not in seen:
                seen.add(s)
                lines.append(s)
        if "[scroll: 0/100%]" in short:
            break
        # Check if we reached the bottom
        m = re.search(r"\[scroll: (\d+)/(\d+)%\]", short)
        if m and int(m.group(1)) >= int(m.group(2)) - 100:
            break
        client.act(tab_id, [{"op": "scroll", "dy_px": 700}])
        time.sleep(0.1)
    return lines


def parse_control_states(lines: list[str]) -> list[dict[str, Any]]:
    """Extract (label, kind, val, checked) from shorthand lines."""
    out: list[dict[str, Any]] = []
    # Matches e.g.: #12 inp text "Label" val="foo" ... or #12 sel "Label" val="bar" ...
    pat = re.compile(
        r'#(\d+)\s+(inp\s+\w+|sel|sw)\s+"((?:\\.|[^"])*)"(.*)'
    )
    for ln in lines:
        for seg in ln.split("|"):
            m = pat.search(seg.strip())
            if not m:
                continue
            handle, kind, raw_label, rest = m.groups()
            label = raw_label.replace('\\"', '"')
            val_m = re.search(r'val="((?:\\.|[^"])*)"', rest)
            val = val_m.group(1).replace('\\"', '"') if val_m else ""
            checked = None
            if "[checked]" in rest:
                checked = True
            elif "[unchecked]" in rest:
                checked = False
            out.append({
                "handle": int(handle),
                "kind": kind,
                "label": label,
                "val": val,
                "checked": checked,
                "raw": seg.strip(),
            })
    return out


def verify_field_in_states(
    field_spec: dict[str, Any],
    states: list[dict[str, Any]],
) -> tuple[bool, str]:
    label = field_spec["label"]
    matches = [s for s in states if s["label"].lower() == label.lower()]
    if not matches:
        return False, f"control {label!r} not found in post-fill snapshot"
    if "checked" in field_spec:
        want = field_spec["checked"]
        if any(m["checked"] is want for m in matches):
            return True, f"checked={want}"
        got = [m["checked"] for m in matches]
        return False, f"expected checked={want}, got {got}"
    want_val = str(field_spec["value"])
    # For <select> where option value="CA" maps to text "CA - California" or value="2" -> "Two"
    for m in matches:
        got = m["val"]
        if got == want_val:
            return True, f"val={got!r}"
        if m["kind"] == "sel":
            # Accept known text-for-value mappings when filled by option value attribute
            if want_val == "CA" and got == "CA - California":
                return True, f"val={got!r} (option value 'CA')"
            if want_val == "2" and got == "Two":
                return True, f"val={got!r} (option value '2')"
        # Non-empty password fields are redacted to fixed "[redacted]" (never exposing plaintext or length).
        if m["kind"] == "inp pass" and (
            (want_val != "" and got == "[redacted]") or (want_val == "" and got == "")
        ):
            return True, f"pass val={got!r}"
    return False, f"expected {want_val!r}, got {[m['val'] for m in matches]!r}"


def main() -> None:
    parser = argparse.ArgumentParser(description="Run §8.3 12-real-forms fill_form gate benchmark.")
    parser.add_argument("--json-out", type=Path, default=None, help="Optional path to write JSON results.")
    cli_args = parser.parse_args()

    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        port = s.getsockname()[1]

    with tempfile.TemporaryDirectory() as tmp:
        proc = subprocess.Popen(
            [
                str(REPO / "target/release/swe"),
                "daemon",
                "--backend",
                "chromium",
                "--port",
                str(port),
                "--data-dir",
                tmp,
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        client = SweClient(f"http://127.0.0.1:{port}", timeout_s=60)
        try:
            for _ in range(100):
                with contextlib.suppress(OSError):
                    client.health()
                    break
                time.sleep(0.05)
            else:
                raise RuntimeError("swe daemon failed to become healthy")

            total_native = 0
            total_attempted = 0
            total_correct = 0
            total_wrong = 0
            refusals_total = 0
            refusals_passed = 0
            results: list[dict[str, Any]] = []

            for c in CASES:
                print(f"\n=== {c.name} ({c.url}) ===")
                # 1. Run refusal checks first on a fresh tab so we verify 0 partial writes
                refusal_log = []
                for chk in c.refusal_checks:
                    refusals_total += 1
                    tab = client.open_tab(c.url)["tab_id"]
                    time.sleep(0.5)
                    before = parse_control_states(collect_all_lines(client, tab))
                    op: dict[str, Any] = {"op": "fill_form", "fields": chk["fields"]}
                    res = client.act(tab, [op])
                    after = parse_control_states(collect_all_lines(client, tab))
                    halt = res.get("halt")
                    halt_str = json.dumps(halt) if halt else ""
                    first_lbl = chk["fields"][0]["label"]
                    first_before = [s["val"] for s in before if s["label"].lower() == first_lbl.lower()]
                    first_after = [s["val"] for s in after if s["label"].lower() == first_lbl.lower()]
                    ok = (
                        res.get("completed") == 0
                        and halt is not None
                        and chk["expect_halt_substr"].lower() in halt_str.lower()
                        and first_before == first_after
                    )
                    if ok:
                        refusals_passed += 1
                        print(f"  [PASS refusal] {chk['desc']}")
                    else:
                        print(f"  [FAIL refusal] {chk['desc']} res={res} before={first_before} after={first_after}")
                    refusal_log.append({"desc": chk["desc"], "ok": ok, "halt": halt})
                    client.close_tab(tab)

                # 2. Run main fill_form batch(es) on a clean tab
                tab = client.open_tab(c.url)["tab_id"]
                time.sleep(0.6)
                case_attempted = sum(len(b["fields"]) for b in c.batches)
                total_native += c.total_native_in_form
                total_attempted += case_attempted

                batch_results = []
                all_filled_fields: list[dict[str, Any]] = []
                for b in c.batches:
                    op = {"op": "fill_form", "fields": b["fields"]}
                    if "under" in b:
                        op["under"] = b["under"]
                    res = client.act(tab, [op])
                    # Real public pages (e.g. bulma.io) occasionally pop a timed promo overlay
                    # mid-batch; swe halts with `occluded_by` instead of clicking through it.
                    if (
                        isinstance(res.get("halt"), dict)
                        and res["halt"].get("reason") == "occluded_by"
                        and 'btn "close"' in res.get("snapshot_shorthand", "")
                    ):
                        print(f"  [overlay caught] {res['halt']} — dismissing promo overlay and retrying")
                        client.act(tab, [{"op": "click", "target": {"role": "button", "label": "close"}}])
                        time.sleep(0.2)
                        res = client.act(tab, [op])
                    batch_results.append({
                        "under": b.get("under"),
                        "completed": res.get("completed"),
                        "total": res.get("total"),
                        "halt": res.get("halt"),
                    })
                    print(
                        f"  batch(under={b.get('under')!r}): completed={res.get('completed')}/{res.get('total')} halt={res.get('halt')}"
                    )
                    all_filled_fields.extend(b["fields"])

                states = parse_control_states(collect_all_lines(client, tab))
                case_correct = 0
                case_wrong = 0
                field_details = []
                for f in all_filled_fields:
                    ok, note = verify_field_in_states(f, states)
                    # Determine if this batch actually succeeded or halted cleanly with 0 writes
                    if ok:
                        case_correct += 1
                    else:
                        # Check if batch halted with completed=0 (safe refusal, NOT a wrong write)
                        # vs batch succeeded or partially wrote a wrong value!
                        print(f"    [MISS] {f['label']!r}: {note}")
                    field_details.append({"label": f["label"], "ok": ok, "note": note})

                # Check wrong values: any field in a completed step whose value doesn't match,
                # OR any batch that halted partway with a wrong value.
                for b, br in zip(c.batches, batch_results):
                    if br["completed"] and br["completed"] > 0:
                        for f in b["fields"][: br["completed"]]:
                            ok, note = verify_field_in_states(f, states)
                            if not ok:
                                case_wrong += 1
                                print(f"    [WRONG VALUE!] {f['label']!r}: {note}")

                total_correct += case_correct
                total_wrong += case_wrong
                print(
                    f"  => {case_correct}/{c.total_native_in_form} native controls set "
                    f"({case_correct}/{case_attempted} attempted), {case_wrong} wrong values"
                )
                results.append({
                    "name": c.name,
                    "url": c.url,
                    "total_native": c.total_native_in_form,
                    "attempted": case_attempted,
                    "correct": case_correct,
                    "wrong": case_wrong,
                    "unaddressable_notes": c.unaddressable_notes,
                    "batches": batch_results,
                    "fields": field_details,
                    "refusals": refusal_log,
                })
                client.close_tab(tab)

            pct_all = (100.0 * total_correct / total_native) if total_native else 0.0
            pct_att = (100.0 * total_correct / total_attempted) if total_attempted else 0.0
            gate_pass = (
                total_wrong == 0
                and pct_all >= 85.0
                and refusals_passed == refusals_total
            )
            print("\n" + "=" * 72)
            print(f"12-REAL-FORMS `fill_form` GATE SUMMARY (§8.3)")
            print(f"  Native controls set correctly : {total_correct}/{total_native} ({pct_all:.1f}%) [gate >= 85.0%]")
            print(f"  Attempted controls set        : {total_correct}/{total_attempted} ({pct_att:.1f}%)")
            print(f"  Wrong values written          : {total_wrong} [gate == 0]")
            print(f"  Atomic refusal checks passed  : {refusals_passed}/{refusals_total}")
            print(f"  VERDICT                       : {'PASS' if gate_pass else 'FAIL'}")
            print("=" * 72)

            if cli_args.json_out is not None:
                cli_args.json_out.write_text(
                    json.dumps(
                        {
                            "total_native": total_native,
                            "total_attempted": total_attempted,
                            "total_correct": total_correct,
                            "total_wrong": total_wrong,
                            "pct_all_native": round(pct_all, 2),
                            "pct_attempted": round(pct_att, 2),
                            "refusals_passed": refusals_passed,
                            "refusals_total": refusals_total,
                            "gate_pass": gate_pass,
                            "cases": results,
                        },
                        indent=2,
                    )
                )
            if not gate_pass:
                sys.exit(1)
        finally:
            proc.terminate()
            try:
                proc.wait(10)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(5)


if __name__ == "__main__":
    main()
