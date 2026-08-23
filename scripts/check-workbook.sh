#!/usr/bin/env bash
# Check one of your own workbooks against Marksheet's conversion round-trip.
#
#   xlsx --> A.ms --> B.xlsx --> B.ms      and then asserts   A.ms == B.ms
#
# Why not compare your original .xlsx against B.xlsx? Marksheet is deliberately
# a subset of XLSX: themes, charts, drawings, docProps, most styling, macros
# and pivot tables have no representation, so nearly every real workbook
# imports as `fidelity: "lossy"`. Byte-identity against the original is
# therefore the wrong bar -- it would only ever be met by a format that is a
# superset of XLSX, which Marksheet does not claim to be.
#
# What *must* hold is that the surviving subset is a fixed point: whatever made
# it into Marksheet on the first import has to survive an export and re-import
# unchanged. A mismatch is a real defect -- a value mangled on each pass, a
# formula rewritten differently, a style or identifier that churns -- and this
# catches those without demanding lossless XLSX fidelity.
#
# Usage:  scripts/check-workbook.sh <file.xlsx|file.csv|file.ms> [--llm-prompt]
#
# Exit codes:
#   0  stable fixed point (a lossy but stable conversion still passes)
#   1  a conversion failed, or the round-trip diverged
#   2  usage or environment problem
#
# Your workbook is only ever read. Every intermediate is written to a temporary
# directory that is removed on exit, never next to your file.
set -uo pipefail

usage() {
  cat <<'USAGE'
usage: scripts/check-workbook.sh <file.xlsx|file.csv|file.ms> [--llm-prompt]

Runs your workbook through Marksheet's conversion round-trip and reports
whether it reaches a stable fixed point.

  --llm-prompt   on failure, also print a self-contained prompt you can hand
                 to an LLM coding agent to investigate and fix the defect. The
                 prompt describes the failure without reproducing your
                 workbook's contents.
  --llm-prompt-with-content
                 same, but embeds an excerpt of the actual difference between
                 the two Marksheet documents. That excerpt contains data from
                 your workbook -- review before sharing it anywhere.
  -h, --help     show this message

exit 0  stable fixed point (a lossy but stable conversion still passes)
exit 1  a conversion failed, or the round-trip diverged
exit 2  usage or environment problem
USAGE
}

INPUT=""
LLM_PROMPT=0
LLM_WITH_CONTENT=0
for arg in "$@"; do
  case "$arg" in
    -h|--help) usage; exit 0 ;;
    --llm-prompt) LLM_PROMPT=1 ;;
    --llm-prompt-with-content) LLM_PROMPT=1; LLM_WITH_CONTENT=1 ;;
    -*) echo "unknown option: $arg" >&2; usage >&2; exit 2 ;;
    *)
      if [ -n "$INPUT" ]; then
        echo "expected exactly one workbook path, also got: $arg" >&2
        exit 2
      fi
      INPUT="$arg"
      ;;
  esac
done

if [ -z "$INPUT" ]; then
  usage >&2
  exit 2
fi

# Resolve the workbook against the caller's directory *before* moving to the
# repository root, so relative paths keep working.
case "$INPUT" in
  /*) INPUT_ABS="$INPUT" ;;
  *) INPUT_ABS="$PWD/$INPUT" ;;
esac

if [ -d "$INPUT_ABS" ]; then
  echo "$INPUT is a directory, not a workbook file" >&2
  exit 2
fi
if [ ! -f "$INPUT_ABS" ]; then
  echo "no such workbook file: $INPUT" >&2
  exit 2
fi
if [ ! -r "$INPUT_ABS" ]; then
  echo "cannot read: $INPUT" >&2
  exit 2
fi

cd "$(dirname "$0")/.." || exit 2

if [ -x ./target/release/marksheet ]; then
  BIN=./target/release/marksheet
elif [ -x ./target/debug/marksheet ]; then
  BIN=./target/debug/marksheet
else
  echo "no marksheet binary found -- build one first:" >&2
  echo "  cargo build --release -p marksheet-cli" >&2
  exit 2
fi

if ! command -v python3 > /dev/null 2>&1; then
  echo "python3 is required to read the conversion reports but was not found." >&2
  echo "  Debian/Ubuntu: sudo apt install python3" >&2
  echo "  macOS:         brew install python3" >&2
  exit 2
fi

TMP="$(mktemp -d)" || exit 2
trap 'rm -rf "$TMP"' EXIT

# Bare CSV has no magic number, and Marksheet source is plain text, so a ZIP
# signature is the only reliable discriminator. The CLI sniffs the bytes itself;
# this only decides which pipeline to drive.
MODE=marksheet
OLE_INPUT=0
MAGIC="$(head -c 8 "$INPUT_ABS" 2>/dev/null | od -An -tx1 | tr -d ' \n')"
case "$MAGIC" in
  504b*)
    MODE=xlsx
    ;;
  d0cf11e0a1b11ae1)
    # Compound File Binary: legacy .xls, or an OOXML package wrapped in the
    # encryption container Excel writes for a password-protected workbook.
    MODE=xlsx
    OLE_INPUT=1
    ;;
  *)
    case "$INPUT_ABS" in
      *.csv|*.CSV) MODE=csv ;;
    esac
    ;;
esac

# ---------------------------------------------------------------- reporting --

# Renders the non-exact outcomes and every diagnostic of a failed stage.
print_report_problems() {
  python3 - "$1" <<'PY'
import json, sys


def place(loc):
    kind = loc.get("kind")
    if kind == "cell":
        return "{}!{}".format(loc.get("sheet"), loc.get("cell"))
    if kind == "range":
        return "{}!{}".format(loc.get("sheet"), loc.get("range"))
    if kind == "table":
        sheet = loc.get("sheet")
        return "table {}{}".format(loc.get("table"), " in {}".format(sheet) if sheet else "")
    if kind == "sheet":
        return "sheet {}".format(loc.get("sheet"))
    if kind == "source":
        return loc.get("source", "?")
    if kind == "xlsx":
        ref = loc.get("reference")
        return "{}{}".format(loc.get("part"), " {}".format(ref) if ref else "")
    return json.dumps(loc, sort_keys=True)


def entries(report, key):
    """Only dict members of a list-valued field survive; anything else is
    malformed and is skipped rather than crashing the whole run."""
    value = report.get(key)
    if not isinstance(value, list):
        return []
    return [item for item in value if isinstance(item, dict)]


def places(item):
    value = item.get("locations")
    if not isinstance(value, list):
        return []
    return [place(loc) for loc in value if isinstance(loc, dict)]


try:
    report = json.load(open(sys.argv[1]))
    if not isinstance(report, dict):
        raise ValueError("conversion report is not a JSON object")

    print("  fidelity: {}".format(report.get("fidelity", "?")))
    for event in entries(report, "outcomes"):
        if event.get("outcome") == "exact":
            continue
        print("  outcome    {:<12} {:<24} {}".format(
            event.get("outcome", "?"), event.get("feature", "?"), event.get("detail", "")))
        for loc in places(event):
            print("               at {}".format(loc))
    for diag in entries(report, "diagnostics"):
        print("  diagnostic {} {:<8} {}".format(
            diag.get("code", "?"), diag.get("severity", "?"), diag.get("message", "")))
        for loc in places(diag):
            print("               at {}".format(loc))
except Exception:
    print("  (no parseable conversion report was produced)")
    raise SystemExit(0)
PY
}

# Aggregates approximated/omitted outcomes so a workbook with a thousand
# unconsumed parts still prints a readable summary.
print_fidelity_losses() {
  python3 - "$@" <<'PY'
import json, sys

MAX_LOCATIONS = 3
MAX_GROUPS = 20


def place(loc):
    kind = loc.get("kind")
    if kind == "cell":
        return "{}!{}".format(loc.get("sheet"), loc.get("cell"))
    if kind == "range":
        return "{}!{}".format(loc.get("sheet"), loc.get("range"))
    if kind == "table":
        sheet = loc.get("sheet")
        return "table {}{}".format(loc.get("table"), " in {}".format(sheet) if sheet else "")
    if kind == "sheet":
        return "sheet {}".format(loc.get("sheet"))
    if kind == "source":
        return loc.get("source", "?")
    if kind == "xlsx":
        ref = loc.get("reference")
        return "{}{}".format(loc.get("part"), " {}".format(ref) if ref else "")
    return json.dumps(loc, sort_keys=True)


printed_any = False
for index in range(1, len(sys.argv), 2):
    label, path = sys.argv[index], sys.argv[index + 1]
    try:
        report = json.load(open(path))
        if not isinstance(report, dict):
            continue
        outcomes = report.get("outcomes")
        if not isinstance(outcomes, list):
            continue
        groups = {}
        for event in outcomes:
            if not isinstance(event, dict):
                continue
            if event.get("outcome") not in ("approximated", "omitted"):
                continue
            key = (event.get("outcome"), event.get("feature", "?"), event.get("detail", ""))
            entry = groups.setdefault(key, {"count": 0, "locations": []})
            entry["count"] += 1
            locations = event.get("locations")
            if isinstance(locations, list):
                entry["locations"].extend(
                    place(loc) for loc in locations if isinstance(loc, dict))
    except Exception:
        continue
    if not groups:
        continue
    printed_any = True
    print("  {}:".format(label))
    ordered = sorted(groups)
    for (outcome, feature, detail) in ordered[:MAX_GROUPS]:
        entry = groups[(outcome, feature, detail)]
        print("    {:<12} {:<24} x{:<5} {}".format(outcome, feature, entry["count"], detail))
        shown = entry["locations"][:MAX_LOCATIONS]
        for loc in shown:
            print("      at {}".format(loc))
        remaining = len(entry["locations"]) - len(shown)
        if remaining > 0:
            print("      ... and {} more location(s)".format(remaining))
    if len(ordered) > MAX_GROUPS:
        print("    ... and {} more feature group(s)".format(len(ordered) - MAX_GROUPS))

if not printed_any:
    print("  none -- every reported feature carried over exactly")
PY
}

# Describes a divergence without reproducing any of it. Line counts and line
# numbers are positions, not content, so this is safe to put in a prompt that
# will be handed to a third party.
print_divergence_shape() {
  local only_a only_b
  only_a="$(diff --old-line-format='%dn ' --new-line-format='' \
    --unchanged-line-format='' "$TMP/a.ms" "$TMP/b.ms" 2>/dev/null)"
  only_b="$(diff --old-line-format='' --new-line-format='%dn ' \
    --unchanged-line-format='' "$TMP/a.ms" "$TMP/b.ms" 2>/dev/null)"
  echo "A.ms total lines:                  $(wc -l < "$TMP/a.ms")"
  echo "B.ms total lines:                  $(wc -l < "$TMP/b.ms")"
  echo "A.ms line positions absent from B: $(printf '%s' "$only_a" | wc -w)"
  echo "B.ms line positions absent from A: $(printf '%s' "$only_b" | wc -w)"
  echo "first differing A.ms line numbers: $(printf '%s' "$only_a" | tr -s ' ' '\n' \
    | head -25 | tr '\n' ' ')"
  echo "first differing B.ms line numbers: $(printf '%s' "$only_b" | tr -s ' ' '\n' \
    | head -25 | tr '\n' ' ')"
}

# Counts of Marksheet's own feature/outcome/diagnostic vocabulary, taken from
# crates/marksheet-convert/src/report.rs. Detail strings and locations are
# deliberately omitted: they can quote sheet labels, number formats, and cell
# references drawn from the workbook.
print_feature_summary() {
  python3 - "$@" <<'PY'
import json, re, sys

ALLOWED_OUTCOMES = ("approximated", "omitted", "unsupported")
ALLOWED_SEVERITY = ("warning", "error")
ALLOWED_FIDELITY = ("lossless", "lossy", "unsupported")
CODE = re.compile(r"^MS[0-9]{4}$")
NAME = re.compile(r"^[a-z0-9_]{1,64}$")

printed = False
for index in range(1, len(sys.argv), 2):
    label, path = sys.argv[index], sys.argv[index + 1]
    fidelity, counts, diags = "?", {}, {}
    try:
        report = json.load(open(path))
        if not isinstance(report, dict):
            continue
        if report.get("fidelity") in ALLOWED_FIDELITY:
            fidelity = report["fidelity"]
        outcomes = report.get("outcomes")
        if isinstance(outcomes, list):
            for event in outcomes:
                if not isinstance(event, dict):
                    continue
                outcome = event.get("outcome")
                if outcome not in ALLOWED_OUTCOMES:
                    continue
                feature = event.get("feature")
                if not isinstance(feature, str) or not NAME.match(feature):
                    feature = "<unnamed>"
                counts[(outcome, feature)] = counts.get((outcome, feature), 0) + 1
        entries = report.get("diagnostics")
        if isinstance(entries, list):
            for diag in entries:
                if not isinstance(diag, dict):
                    continue
                code = diag.get("code")
                if not isinstance(code, str) or not CODE.match(code):
                    code = "<unknown>"
                severity = diag.get("severity")
                if severity not in ALLOWED_SEVERITY:
                    severity = "?"
                diags[(code, severity)] = diags.get((code, severity), 0) + 1
    except Exception:
        continue
    printed = True
    print("  {} (fidelity: {})".format(label, fidelity))
    for key in sorted(counts):
        print("    {:<12} {:<36} x{}".format(key[0], key[1], counts[key]))
    for key in sorted(diags):
        print("    diagnostic {} {:<8} x{}".format(key[0], key[1], diags[key]))
    if not counts and not diags:
        print("    (no non-exact outcomes and no diagnostics)")
if not printed:
    print("  (no readable conversion reports)")
PY
}

fidelity_of() {
  python3 -c "import json,sys;print(json.load(open(sys.argv[1])).get('fidelity','?'))" "$1" 2>/dev/null \
    || echo "?"
}

# Runs one conversion stage. $1 label, $2 slug, $3 destination, rest: CLI args.
STAGE_LABEL=""
STAGE_SLUG=""
run_stage() {
  STAGE_LABEL="$1"; STAGE_SLUG="$2"; local dest="$3"; shift 3
  local code
  timeout 300 "$BIN" convert "$@" --output "$dest" \
    > "$TMP/$STAGE_SLUG.json" 2> "$TMP/$STAGE_SLUG.err"
  code=$?
  if [ $code -eq 0 ]; then
    printf '%-40s ok (%s)\n' "$STAGE_LABEL" "$(fidelity_of "$TMP/$STAGE_SLUG.json")"
    return 0
  fi
  # `marksheet convert` reserves exit 2 for filesystem and output-stream
  # failures. That is a problem with this machine, not with the workbook, so it
  # must not be reported as a conversion defect.
  if [ $code -eq 2 ]; then
    printf '%-40s ENVIRONMENT FAILURE (exit 2)\n' "$STAGE_LABEL"
    echo
    echo "marksheet reported an operational failure -- a filesystem or"
    echo "output-stream error -- rather than a conversion problem. This is not a"
    echo "defect in your workbook and is not worth reporting as a Marksheet bug."
    if [ -s "$TMP/$STAGE_SLUG.err" ]; then
      sed 's/^/  /' "$TMP/$STAGE_SLUG.err"
    fi
    exit 2
  fi
  if [ $code -eq 124 ]; then
    printf '%-40s FAILED (timed out after 300s)\n' "$STAGE_LABEL"
  else
    printf '%-40s FAILED (exit %d)\n' "$STAGE_LABEL" "$code"
  fi
  echo
  echo "conversion report:"
  print_report_problems "$TMP/$STAGE_SLUG.json"
  if [ -s "$TMP/$STAGE_SLUG.err" ]; then
    echo "stderr:"
    sed 's/^/  /' "$TMP/$STAGE_SLUG.err"
  fi
  return 1
}

echo "marksheet check-workbook"
echo "input:  $INPUT_ABS"
echo "binary: $BIN"

FAILED_STAGE=""
FAILED_SLUG=""
DIVERGED=0
DIFF_KIND=none
REPORTS=()

case "$MODE" in
  xlsx)
    echo "mode:   xlsx round-trip (xlsx -> A.ms -> B.xlsx -> B.ms)"
    if [ "$OLE_INPUT" -eq 1 ]; then
      echo "note:   this file is a Compound File Binary (OLE2) container rather"
      echo "        than an OOXML package -- typically a legacy .xls, or an .xlsx"
      echo "        that Excel encrypted because it is password-protected."
      echo "        Marksheet reads neither, so the import below is expected to"
      echo "        fail. Re-save it as an unprotected .xlsx and try again."
    fi
    echo
    if run_stage "stage 1/3  xlsx -> A.ms" s1 "$TMP/a.ms" --to marksheet "$INPUT_ABS"; then
      REPORTS+=("import (your file -> A.ms)" "$TMP/s1.json")
      if run_stage "stage 2/3  A.ms -> B.xlsx" s2 "$TMP/b.xlsx" --to xlsx "$TMP/a.ms"; then
        REPORTS+=("export (A.ms -> B.xlsx)" "$TMP/s2.json")
        if run_stage "stage 3/3  B.xlsx -> B.ms" s3 "$TMP/b.ms" --to marksheet "$TMP/b.xlsx"; then
          REPORTS+=("re-import (B.xlsx -> B.ms)" "$TMP/s3.json")
        else
          FAILED_STAGE="stage 3/3  B.xlsx -> B.ms"; FAILED_SLUG="$STAGE_SLUG"
        fi
      else
        FAILED_STAGE="stage 2/3  A.ms -> B.xlsx"; FAILED_SLUG="$STAGE_SLUG"
      fi
    else
      FAILED_STAGE="stage 1/3  xlsx -> A.ms"; FAILED_SLUG="$STAGE_SLUG"
    fi
    ;;
  marksheet)
    echo "mode:   marksheet fixed point (your.ms -> P.xlsx -> A.ms -> B.xlsx -> B.ms)"
    echo "note:   the first pass drops anything XLSX cannot carry -- comments,"
    echo "        chosen style names, @apply directives. That is expected. The"
    echo "        check is that the surviving projection A.ms is then stable."
    echo
    timeout 300 "$BIN" check "$INPUT_ABS" > "$TMP/check.txt" 2>&1
    check_code=$?
    if [ "$check_code" -eq 2 ]; then
      printf '%-40s ENVIRONMENT FAILURE (exit 2)\n' "stage 0/4  validate your.ms"
      echo
      echo "marksheet check reported an operational failure rather than a"
      echo "validation problem. This is an environment issue, not a defect:"
      sed 's/^/  /' "$TMP/check.txt"
      exit 2
    fi
    if [ "$check_code" -ne 0 ]; then
      printf '%-40s FAILED\n' "stage 0/4  validate your.ms"
      echo
      echo "marksheet check:"
      sed 's/^/  /' "$TMP/check.txt"
      FAILED_STAGE="stage 0/4  validate your.ms"; FAILED_SLUG=""
    else
      printf '%-40s ok\n' "stage 0/4  validate your.ms"
      if run_stage "stage 1/4  your.ms -> P.xlsx" s1 "$TMP/p.xlsx" --to xlsx "$INPUT_ABS"; then
        REPORTS+=("first export (your.ms -> P.xlsx)" "$TMP/s1.json")
        if run_stage "stage 2/4  P.xlsx -> A.ms" s2 "$TMP/a.ms" --to marksheet "$TMP/p.xlsx"; then
          REPORTS+=("projection (P.xlsx -> A.ms)" "$TMP/s2.json")
          if run_stage "stage 3/4  A.ms -> B.xlsx" s3 "$TMP/b.xlsx" --to xlsx "$TMP/a.ms"; then
            REPORTS+=("export (A.ms -> B.xlsx)" "$TMP/s3.json")
            if run_stage "stage 4/4  B.xlsx -> B.ms" s4 "$TMP/b.ms" --to marksheet "$TMP/b.xlsx"; then
              REPORTS+=("re-import (B.xlsx -> B.ms)" "$TMP/s4.json")
            else
              FAILED_STAGE="stage 4/4  B.xlsx -> B.ms"; FAILED_SLUG="$STAGE_SLUG"
            fi
          else
            FAILED_STAGE="stage 3/4  A.ms -> B.xlsx"; FAILED_SLUG="$STAGE_SLUG"
          fi
        else
          FAILED_STAGE="stage 2/4  P.xlsx -> A.ms"; FAILED_SLUG="$STAGE_SLUG"
        fi
      else
        FAILED_STAGE="stage 1/4  your.ms -> P.xlsx"; FAILED_SLUG="$STAGE_SLUG"
      fi
    fi
    ;;
  csv)
    echo "mode:   csv import check (csv -> A.ms, then validate)"
    echo "note:   a csv -> ... -> csv round-trip is not checked. CSV export needs"
    echo "        an explicit --table or --sheet plus --range selection, so there"
    echo "        is no single selector-free csv fixed point to assert."
    echo
    if run_stage "stage 1/2  csv -> A.ms" s1 "$TMP/a.ms" --to marksheet "$INPUT_ABS"; then
      REPORTS+=("import (your file -> A.ms)" "$TMP/s1.json")
      timeout 300 "$BIN" check "$TMP/a.ms" > "$TMP/check.txt" 2>&1
      check_code=$?
      if [ "$check_code" -eq 2 ]; then
        printf '%-40s ENVIRONMENT FAILURE (exit 2)\n' "stage 2/2  validate A.ms"
        echo
        echo "marksheet check reported an operational failure rather than a"
        echo "validation problem. This is an environment issue, not a defect:"
        sed 's/^/  /' "$TMP/check.txt"
        exit 2
      fi
      if [ "$check_code" -eq 0 ]; then
        printf '%-40s ok\n' "stage 2/2  validate A.ms"
      else
        printf '%-40s FAILED\n' "stage 2/2  validate A.ms"
        echo
        echo "marksheet check:"
        sed "s|$TMP/a.ms|A.ms|g; s/^/  /" "$TMP/check.txt"
        FAILED_STAGE="stage 2/2  validate A.ms"; FAILED_SLUG=""
      fi
    else
      FAILED_STAGE="stage 1/2  csv -> A.ms"; FAILED_SLUG="$STAGE_SLUG"
    fi
    ;;
esac

# ---------------------------------------------------------------- fixed point --

if [ -z "$FAILED_STAGE" ] && [ -f "$TMP/a.ms" ] && [ -f "$TMP/b.ms" ]; then
  if cmp -s "$TMP/a.ms" "$TMP/b.ms"; then
    printf '%-40s ok (A.ms and B.ms are byte-identical)\n' "fixed point"
  else
    DIVERGED=1
    printf '%-40s DIVERGED (A.ms and B.ms differ)\n' "fixed point"
    echo
    # `marksheet diff` writes real semantic changes to stdout and diagnostics
    # (invalid input, MS3001 bounded-work refusals) to stderr, and exits 1 for
    # both. The streams, not the exit status, tell the two apart -- so an
    # error payload is never presented as though it were a diff.
    timeout 300 "$BIN" diff "$TMP/a.ms" "$TMP/b.ms" > "$TMP/diff.out" 2> "$TMP/diff.err"
    diff_code=$?
    if [ "$diff_code" -eq 0 ]; then
      DIFF_KIND=equal
    elif [ -s "$TMP/diff.out" ]; then
      DIFF_KIND=differences
    else
      DIFF_KIND=unavailable
    fi

    case "$DIFF_KIND" in
      differences)
        echo "semantic comparison: DIFFERENCES (marksheet diff A.ms B.ms)"
        sed 's/^/  /' "$TMP/diff.out" | head -60
        if [ "$(wc -l < "$TMP/diff.out")" -gt 60 ]; then
          echo "  ... output truncated at 60 lines"
        fi
        ;;
      equal)
        echo "semantic comparison: EQUAL -- the two workbooks mean the same thing"
        echo "but are spelled differently. That is a canonicalization instability,"
        echo "and it is still a defect worth reporting."
        ;;
      unavailable)
        echo "semantic comparison: UNAVAILABLE -- marksheet diff declined to"
        echo "compare these workbooks and reported:"
        sed "s|$TMP/a.ms|A.ms|g; s|$TMP/b.ms|B.ms|g; s/^/  /" "$TMP/diff.err" | head -20
        echo "This is a limit of the comparator, not the verdict. The byte-level"
        echo "divergence below is what fails the check."
        ;;
    esac
    echo
    echo "first textual difference:"
    diff "$TMP/a.ms" "$TMP/b.ms" 2>/dev/null | head -20 | sed 's/^/  /'
  fi
fi

# ------------------------------------------------------------------ fidelity --

echo
echo "fidelity notes (features Marksheet does not carry over exactly):"
if [ ${#REPORTS[@]} -gt 0 ]; then
  print_fidelity_losses "${REPORTS[@]}"
else
  echo "  none recorded -- no stage produced a readable report"
fi

# ------------------------------------------------------------------- verdict --

echo
if [ -n "$FAILED_STAGE" ]; then
  echo "verdict: FAIL -- conversion failed at $FAILED_STAGE"
  STATUS=1
elif [ "$DIVERGED" -eq 1 ]; then
  echo "verdict: FAIL -- round-trip is not a fixed point (A.ms != B.ms)"
  STATUS=1
elif [ "$MODE" = "csv" ]; then
  echo "verdict: PASS -- the CSV imported and the result validates"
  STATUS=0
else
  echo "verdict: PASS -- round-trip is a stable fixed point"
  STATUS=0
fi

if [ "$STATUS" -eq 0 ] && [ "$MODE" = "csv" ]; then
  echo "The CSV imported and its Marksheet projection validates. No fixed-point"
  echo "check was run: see the note above for why CSV export needs a selector."
elif [ "$STATUS" -eq 0 ]; then
  echo "Lossy is expected and fine: Marksheet is a deliberate subset of XLSX."
  echo "Stability of the surviving subset is the bar, and it was met."
fi

# --------------------------------------------------------------- llm prompt --

if [ "$LLM_PROMPT" -eq 1 ] && [ "$STATUS" -eq 0 ]; then
  echo
  if [ "$MODE" = "csv" ]; then
    echo "--llm-prompt: nothing to fix -- this CSV imported and validated cleanly."
  else
    echo "--llm-prompt: nothing to fix -- this workbook already round-trips cleanly."
  fi
fi

if [ "$LLM_PROMPT" -eq 1 ] && [ "$STATUS" -ne 0 ]; then
  if [ -n "$FAILED_STAGE" ]; then
    problem="conversion failed at $FAILED_STAGE"
  else
    problem="the round-trip is not a fixed point: A.ms and B.ms differ byte-for-byte"
  fi
  echo
  echo "----- BEGIN LLM PROMPT -----"
  cat <<PROMPT
You are fixing a bug in Marksheet (https://github.com/mattsoldo/marksheet).

Marksheet is a plain-text, Git-friendly spreadsheet format with a Rust
reference implementation. It defines a deterministic textual workbook syntax, a
portable formula dialect (portable-a1@1), and converters to and from XLSX and
CSV. It is deliberately a *subset* of XLSX -- themes, charts, drawings, macros
and most styling have no representation -- so a lossy import is expected and
correct. What must hold is that the surviving subset is a fixed point:

    workbook --> A.ms --> B.xlsx --> B.ms       requires   A.ms == B.ms

PROBLEM

A user ran scripts/check-workbook.sh on their own $MODE workbook and $problem.
PROMPT

  echo
  echo "DATA SHARING"
  echo
  if [ "$LLM_WITH_CONTENT" -eq 1 ]; then
    echo "WARNING: the excerpt below contains data from the user's workbook --"
    echo "cell values, formulas, labels, and dates as they appear in the"
    echo "converted Marksheet documents. It was included because the script was"
    echo "run with --llm-prompt-with-content. Review this prompt before sharing"
    echo "it with any third party or hosted service."
  elif [ -n "$FAILED_STAGE" ]; then
    echo "The workbook body is not reproduced in this prompt: no cells, formulas,"
    echo "or labels were copied out of it. What follows is Marksheet's own"
    echo "marksheet-conversion@1 diagnostic output. A conversion error can quote"
    echo "the individual value it failed to convert, so treat the report as"
    echo "possibly sensitive even though the workbook itself is not included."
    echo "Running the script with --llm-prompt-with-content would add a real"
    echo "diff excerpt; that was not done here."
  else
    echo "The workbook is not reproduced in this prompt. The divergence is"
    echo "described below by line counts and line numbers only, and the fidelity"
    echo "summary lists Marksheet's own feature and outcome names with counts."
    echo "No cell values, formulas, or labels are included. Running the script"
    echo "with --llm-prompt-with-content would add a real diff excerpt; that was"
    echo "not done here."
  fi

  if [ -n "$FAILED_STAGE" ]; then
    slug="$FAILED_SLUG"
    if [ -n "$slug" ] && [ -s "$TMP/$slug.json" ]; then
      echo
      echo "The marksheet-conversion@1 report emitted by the failing stage:"
      echo
      head -c 6000 "$TMP/$slug.json"
      if [ "$(wc -c < "$TMP/$slug.json")" -gt 6000 ]; then
        echo "... (report truncated at 6000 bytes)"
      fi
    fi
    if [ -n "$slug" ] && [ -s "$TMP/$slug.err" ]; then
      echo
      echo "stderr from the failing stage:"
      head -c 1000 "$TMP/$slug.err"
    fi
    if [ -s "$TMP/check.txt" ]; then
      echo
      echo "marksheet check output:"
      head -c 2000 "$TMP/check.txt"
    fi
  else
    echo
    case "$DIFF_KIND" in
      differences)
        echo "marksheet diff reports real semantic differences between A.ms and"
        echo "B.ms, so meaning -- not just spelling -- changed across the"
        echo "round-trip."
        ;;
      equal)
        echo "marksheet diff reports the two workbooks as semantically EQUAL, so"
        echo "this is a canonicalization instability: the same meaning is being"
        echo "spelled two different ways across the round-trip. Still a defect."
        ;;
      unavailable)
        echo "marksheet diff could not compare the two workbooks -- it declined"
        echo "with a diagnostic rather than producing a change list, so the"
        echo "semantic nature of the divergence is unknown. The byte-level"
        echo "difference is what fails the check."
        ;;
    esac

    if [ "$LLM_WITH_CONTENT" -eq 1 ]; then
      if [ -s "$TMP/diff.out" ]; then
        echo
        echo "Semantic diff between A.ms and B.ms (marksheet diff), truncated:"
        echo
        sed "s|$TMP/a.ms|A.ms|g; s|$TMP/b.ms|B.ms|g" "$TMP/diff.out" | head -40
      fi
      if [ -s "$TMP/diff.err" ]; then
        echo
        echo "marksheet diff diagnostics:"
        echo
        sed "s|$TMP/a.ms|A.ms|g; s|$TMP/b.ms|B.ms|g" "$TMP/diff.err" | head -20
      fi
      echo
      echo "First textual differences (unified diff of A.ms against B.ms):"
      echo
      diff -u --label A.ms --label B.ms "$TMP/a.ms" "$TMP/b.ms" 2>/dev/null | head -60
    else
      echo
      echo "Shape of the divergence (positions only, no workbook content):"
      echo
      print_divergence_shape
      echo
      echo "Conversion outcomes recorded by each stage (feature names and counts"
      echo "from Marksheet's own report vocabulary):"
      echo
      if [ ${#REPORTS[@]} -gt 0 ]; then
        print_feature_summary "${REPORTS[@]}"
      else
        echo "  (no readable conversion reports)"
      fi
    fi
  fi

  cat <<'PROMPT'

WHAT TO DO

1. Reproduce first, with a minimized fixture. Do NOT ask the user for their
   workbook -- it may be confidential. Instead, shrink the problem to the
   smallest synthetic input that still shows it, guided by the DATA SHARING
   note above. test-corpus/generate.py is the precedent: the
   project generates deterministic OOXML rather than checking in copied Office
   files, and tests/conversion/ follows the same rule.
2. Read the relevant specification before changing behavior. SPEC.md defines
   the format and the portable-a1@1 formula dialect; IMPLEMENTATION.md covers
   the reference implementation's structure and invariants.
3. The XLSX converters live in crates/marksheet-convert/src/xlsx/ --
   import.rs (XLSX to Marksheet), export.rs (Marksheet to XLSX), package.rs
   (OOXML package handling), xml.rs, and structured.rs. The fidelity report
   types are in crates/marksheet-convert/src/report.rs.
4. Add a regression test next to the existing conversion tests, following the
   conventions already used in import.rs and export.rs.
5. Verify:
      cargo test -p marksheet-convert --locked
      cargo test --workspace
      cargo clippy --workspace --all-targets --all-features -- -D warnings
      cargo fmt --check
   Then re-run the corpus round-trip gate: ./test-corpus/roundtrip.sh
6. Open a pull request following CONTRIBUTING.md. Note that CONTRIBUTING.md
   requires every pull request to disclose each AI agent model used, including
   its specific model name and effort level, whether an oppositional review was
   performed, and the reviewing model's name and effort level. State this
   explicitly in the pull request description.

Prefer the smallest coherent fix that addresses the underlying cause. If the
correct behavior is genuinely ambiguous under SPEC.md, say so and open an issue
rather than guessing.
PROMPT
  echo "----- END LLM PROMPT -----"
fi

exit "$STATUS"
