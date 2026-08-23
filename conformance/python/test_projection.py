"""Regression tests for the independent byte-oriented conformance consumer."""

from __future__ import annotations

import json
import subprocess
import sys
import unittest
from pathlib import Path

from generate_projections import (
    AVAILABLE_EXTENSIONS,
    MANIFEST,
    discover_sources,
    fixture_id,
    projection_name,
)
from marksheet_projection import (
    ISO_4217_CURRENCY_CODES,
    MAX_CSV_FIELD_BYTES,
    MAX_CSV_FIELDS_PER_ROW,
    MAX_CSV_ROWS,
    MAX_DIAGNOSTICS,
    MAX_INPUT_BYTES,
    MAX_PHYSICAL_LINES,
    MAX_TOKEN_BYTES,
    dump_projection,
    is_iso_4217_currency_code,
    project_bytes,
)


ROOT = Path(__file__).resolve().parents[2]


def codes(projection: dict) -> list[str]:
    return [diagnostic["code"] for diagnostic in projection["diagnostics"]]


class ExistingCorpusTests(unittest.TestCase):
    def test_iso_4217_currency_policy_loads_the_shared_snapshot(self) -> None:
        self.assertEqual(len(ISO_4217_CURRENCY_CODES), 307)
        for code in ("USD", "BGN", "XCG", "ZWG", "XTS", "XXX"):
            self.assertTrue(is_iso_4217_currency_code(code), code)
        for code in ("CNH", "ZZZ", "usd", "US", "USDD", "US1"):
            self.assertFalse(is_iso_4217_currency_code(code), code)

    def test_valid_fixtures_have_no_errors_and_expected_warnings(self) -> None:
        valid = ROOT / "tests" / "conformance" / "valid"
        for fixture in (source for source in discover_sources() if source.parent == valid):
            with self.subTest(fixture=fixture.name):
                projection = project_bytes(fixture.read_bytes())
                self.assertFalse(
                    [item for item in projection["diagnostics"] if item["severity"] == "error"],
                    dump_projection(projection),
                )
                expected = fixture.with_suffix(".diagnostics").read_text(encoding="utf-8").split()
                self.assertEqual(codes(projection), expected)

    def test_invalid_fixtures_match_the_normative_diagnostic_sidecars_exactly(self) -> None:
        for fixture in sorted((ROOT / "tests" / "conformance" / "invalid").glob("*.ms")):
            with self.subTest(fixture=fixture.name):
                expected = fixture.with_suffix(".diagnostics").read_text(encoding="utf-8").split()
                actual = codes(project_bytes(fixture.read_bytes()))
                self.assertEqual(actual, expected)

    def test_roundtrip_sources_remain_structurally_parseable(self) -> None:
        for fixture in sorted((ROOT / "tests" / "roundtrip").glob("*.ms")):
            with self.subTest(fixture=fixture.name):
                projection = project_bytes(fixture.read_bytes())
                self.assertFalse([item for item in projection["diagnostics"] if item["severity"] == "error"])

    def test_checked_in_projections_match_generator(self) -> None:
        result = subprocess.run(
            [sys.executable, "conformance/python/generate_projections.py", "--check"],
            cwd=ROOT,
            text=True,
            capture_output=True,
            check=False,
        )
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_manifest_is_a_bijection_over_the_full_declared_corpus(self) -> None:
        manifest = json.loads(MANIFEST.read_text(encoding="utf-8"))
        expected_sources = [source.relative_to(ROOT).as_posix() for source in discover_sources()]
        self.assertEqual([fixture["source"] for fixture in manifest["fixtures"]], expected_sources)
        self.assertEqual(manifest["available_extensions"], list(AVAILABLE_EXTENSIONS))
        self.assertEqual(
            [fixture["projection"] for fixture in manifest["fixtures"]],
            [projection_name(source, discover_sources()) for source in discover_sources()],
        )
        self.assertEqual(
            [fixture["id"] for fixture in manifest["fixtures"]],
            [fixture_id(source, discover_sources()) for source in discover_sources()],
        )
        self.assertEqual(len({fixture["projection"] for fixture in manifest["fixtures"]}), len(expected_sources))
        self.assertEqual(len({fixture["id"] for fixture in manifest["fixtures"]}), len(expected_sources))

    def test_invalid_recovery_keeps_only_semantically_lowered_objects(self) -> None:
        invalid = ROOT / "tests" / "conformance" / "invalid"
        bad_property = project_bytes((invalid / "bad_property.ms").read_bytes())
        self.assertEqual(
            bad_property["workbook"]["book"],
            {"span": [16, 49], "properties": {"locale": "en-US"}},
        )

        style = project_bytes((invalid / "invalid_style_geometry_scalar.ms").read_bytes())
        self.assertEqual(style["workbook"]["styles"][0]["properties"], {"number": "currency"})
        self.assertEqual([item["kind"] for item in style["workbook"]["sheets"][0]["items"]], ["block"])

        malformed = project_bytes((invalid / "malformed_csv.ms").read_bytes())
        recovered = malformed["workbook"]["sheets"][0]["items"][0]["rows"][0][0]
        self.assertEqual(recovered["source"]["raw"], '"unterminated\n@end\n')
        self.assertEqual(recovered["value"], {"kind": "text", "value": "unterminated\n@end\n"})

        bare_directive = project_bytes(
            (ROOT / "tests" / "conformance" / "valid" / "bare_directive_text.ms").read_bytes()
        )
        self.assertEqual(bare_directive["workbook"]["sheets"][0]["id"], "sheet1")
        self.assertEqual(bare_directive["workbook"]["sheets"][0]["items"][0]["rows"][0][0]["value"], {
            "kind": "text",
            "value": "@sheet main Main",
        })

        self.assertEqual(
            project_bytes((invalid / "nonrectangular_block.ms").read_bytes())["workbook"]["sheets"][0]["items"],
            [],
        )
        overlap = project_bytes((invalid / "overlap.ms").read_bytes())
        self.assertEqual(len(overlap["workbook"]["sheets"][0]["items"]), 1)
        self.assertEqual(
            project_bytes((invalid / "unresolved_name.ms").read_bytes())["workbook"]["names"], []
        )
        sheet_boundary = project_bytes((invalid / "sheet_boundary_recovery.ms").read_bytes())
        self.assertEqual(
            [sheet["id"] for sheet in sheet_boundary["workbook"]["sheets"]], ["first", "final"]
        )
        self.assertEqual(codes(sheet_boundary).count("MS1102"), 1)


class BareCsvTests(unittest.TestCase):
    def test_datetime_scalars_require_strict_rfc3339_offsets(self) -> None:
        valid = {
            b"2026-08-16T14:30:00Z\n": "2026-08-16T14:30:00Z",
            b"2026-08-16T10:30:00-04:00\n": "2026-08-16T10:30:00-04:00",
            b"2026-08-16T14:30:00.125+02:30\n": "2026-08-16T14:30:00.125+02:30",
            b"2026-08-16T14:30:00.123456789Z\n": "2026-08-16T14:30:00.123456789Z",
        }
        for source, value in valid.items():
            with self.subTest(source=source):
                projection = project_bytes(source)
                self.assertEqual(projection["diagnostics"], [])
                cell = projection["workbook"]["sheets"][0]["items"][0]["rows"][0][0]
                self.assertEqual(cell["value"], {"kind": "datetime", "value": value})

        for source in (
            b"2026-01-01T12:00:00+01:60\n",
            b"2026-01-01T12:00:00+24:00\n",
            b"2026-01-01T12:00:00.1234567890Z\n",
            b"2026-01-01T12:00:00\n",
        ):
            with self.subTest(source=source):
                projection = project_bytes(source)
                self.assertEqual(codes(projection), ["MS2201"])
                cell = projection["workbook"]["sheets"][0]["items"][0]["rows"][0][0]
                self.assertEqual(cell["value"], {"kind": "text", "value": source.rstrip().decode()})

    def test_non_rfc3339_datetime_lookalikes_remain_text(self) -> None:
        source = b"2026-01-01T12:00:00+01:00:30\n"

        projection = project_bytes(source)

        self.assertEqual(projection["diagnostics"], [])
        cell = projection["workbook"]["sheets"][0]["items"][0]["rows"][0][0]
        self.assertEqual(cell["value"], {"kind": "text", "value": "2026-01-01T12:00:00+01:00:30"})

    def test_scalar_dates_require_ascii_digits(self) -> None:
        for value in (
            "٢٠٢٦-٠٨-١٦",
            "٢٠٢٦-٠٨-١٦T١٤:٣٠:٠٠+٠٢:٣٠",
        ):
            with self.subTest(value=value):
                projection = project_bytes(f"{value}\n".encode())
                self.assertEqual(projection["diagnostics"], [])
                cell = projection["workbook"]["sheets"][0]["items"][0]["rows"][0][0]
                self.assertEqual(cell["value"], {"kind": "text", "value": value})

    def test_bare_csv_projects_an_implicit_sheet_and_unnamed_a1_block(self) -> None:
        data = b'Name,Count,Active,When,Formula,Note\nWidget,4,true,2026-08-22,=B2*2,"line\nbreak"\n'
        projection = project_bytes(data)

        self.assertEqual(projection["diagnostics"], [])
        [sheet] = projection["workbook"]["sheets"]
        self.assertEqual(sheet["id"], "sheet1")
        self.assertEqual(sheet["label"], "Sheet 1")
        self.assertEqual(sheet["span"], [0, len(data)])
        [block] = sheet["items"]
        self.assertEqual(block["kind"], "block")
        self.assertNotIn("id", block)
        self.assertEqual(block["anchor"], {"column": 1, "row": 1})
        self.assertEqual(block["span"], [0, len(data)])
        self.assertEqual(block["body_span"], [0, len(data)])
        values = [cell["value"] for cell in block["rows"][1]]
        self.assertEqual(values[1], {"kind": "number", "value": "4"})
        self.assertEqual(values[2], {"kind": "boolean", "value": True})
        self.assertEqual(values[3], {"kind": "date", "value": "2026-08-22"})
        self.assertEqual(values[4], {"kind": "formula", "value": "=B2*2"})
        self.assertEqual(values[5], {"kind": "text", "value": "line\nbreak"})

    def test_extension_pair_is_discovered_as_one_content_grammar(self) -> None:
        sources = discover_sources()
        csv_source = ROOT / "tests" / "conformance" / "valid" / "bare_csv.csv"
        ms_source = ROOT / "tests" / "conformance" / "valid" / "bare_csv.ms"

        self.assertIn(csv_source, sources)
        self.assertIn(ms_source, sources)
        self.assertEqual(csv_source.read_bytes(), ms_source.read_bytes())
        self.assertEqual(project_bytes(csv_source.read_bytes()), project_bytes(ms_source.read_bytes()))
        self.assertNotEqual(projection_name(csv_source, sources), projection_name(ms_source, sources))
        self.assertEqual(projection_name(csv_source, sources), "bare_csv.csv.json")
        self.assertEqual(projection_name(ms_source, sources), "bare_csv.ms.json")
        self.assertNotEqual(fixture_id(csv_source, sources), fixture_id(ms_source, sources))

    def test_bare_csv_rejects_ragged_rows_without_inventing_a_table(self) -> None:
        projection = project_bytes(b"Name,Count\nWidget\n")

        self.assertEqual(codes(projection), ["MS1204"])
        sheet = projection["workbook"]["sheets"][0]
        self.assertEqual(sheet["id"], "sheet1")
        self.assertEqual(sheet["items"], [])

    def test_bare_csv_syntax_diagnostics_identify_the_offending_row(self) -> None:
        projection = project_bytes(b"ok\nbad\"quote\n")

        [diagnostic] = projection["diagnostics"]
        self.assertEqual(diagnostic["code"], "MS1102")
        self.assertEqual(diagnostic["span"], [3, 12])

    def test_bare_csv_lone_cr_splits_unquoted_records_like_the_reference_parser(self) -> None:
        projection = project_bytes(b"a\rb")

        self.assertEqual(codes(projection), ["MS1102"])
        [diagnostic] = projection["diagnostics"]
        self.assertEqual(diagnostic["span"], [0, 3])
        rows = projection["workbook"]["sheets"][0]["items"][0]["rows"]
        self.assertEqual(
            rows,
            [
                [{"source": {"span": [0, 1], "raw": "a"}, "value": {"kind": "text", "value": "a"}}],
                [{"source": {"span": [2, 3], "raw": "b"}, "value": {"kind": "text", "value": "b"}}],
            ],
        )

    def test_bare_csv_lone_cr_in_a_quoted_field_normalizes_like_the_reference_parser(self) -> None:
        projection = project_bytes(b'"a\rb"')

        self.assertEqual(codes(projection), ["MS1102"])
        [diagnostic] = projection["diagnostics"]
        self.assertEqual(diagnostic["span"], [0, 5])
        cell = projection["workbook"]["sheets"][0]["items"][0]["rows"][0][0]
        self.assertEqual(cell["source"], {"span": [0, 5], "raw": '"a\rb"'})
        self.assertEqual(cell["value"], {"kind": "text", "value": "a\nb"})

    def test_bare_csv_normalizes_duplicate_lone_cr_diagnostics_after_span_projection(self) -> None:
        projection = project_bytes(b"a\rb\rc")

        self.assertEqual(codes(projection), ["MS1102"])
        self.assertEqual(projection["diagnostics"][0]["span"], [0, 5])
        rows = projection["workbook"]["sheets"][0]["items"][0]["rows"]
        self.assertEqual([row[0]["value"] for row in rows], [
            {"kind": "text", "value": "a"},
            {"kind": "text", "value": "b"},
            {"kind": "text", "value": "c"},
        ])

    def test_bare_csv_normalizes_unterminated_quote_and_lone_cr_diagnostics(self) -> None:
        projection = project_bytes(b'"a\r')

        self.assertEqual(codes(projection), ["MS1102"])
        self.assertEqual(projection["diagnostics"][0]["span"], [0, 3])
        cell = projection["workbook"]["sheets"][0]["items"][0]["rows"][0][0]
        self.assertEqual(cell["value"], {"kind": "text", "value": "a\n"})

    def test_bare_csv_unterminated_quote_reports_the_opening_field_line(self) -> None:
        for source, span in {
            b'\n"\n': [1, 2],
            b'a\n"\n': [2, 3],
            b'"a\r': [0, 3],
        }.items():
            with self.subTest(source=source):
                projection = project_bytes(source)

                self.assertEqual(codes(projection), ["MS1102"])
                self.assertEqual(projection["diagnostics"][0]["span"], span)

    def test_invalid_utf8_bare_csv_still_reports_lone_cr_csv_syntax_without_a_workbook(self) -> None:
        projection = project_bytes(b"a\r\xff")

        self.assertEqual(codes(projection), ["MS1003", "MS1102"])
        self.assertEqual([item["span"] for item in projection["diagnostics"]], [[0, 3], [0, 3]])
        self.assertEqual(projection["workbook"]["sheets"], [])

    def test_empty_bare_csv_is_invalid(self) -> None:
        projection = project_bytes(b"")

        self.assertEqual(codes(projection), ["MS1101"])
        self.assertEqual(projection["workbook"]["sheets"][0]["items"], [])

    def test_reserved_marker_candidates_never_fall_back_to_bare_csv(self) -> None:
        projection = project_bytes(b"#!marksheet nope\nName,Count\n")

        self.assertIn("MS1001", codes(projection))
        self.assertEqual(projection["workbook"]["sheets"], [])


class AlignedGridTests(unittest.TestCase):
    def test_first_row_probe_selects_aligned_grid_and_keeps_implicit_projection(self) -> None:
        data = "Name │ Count\nTea  │ 2\n".encode()
        projection = project_bytes(data)

        self.assertEqual(projection["diagnostics"], [], dump_projection(projection))
        [sheet] = projection["workbook"]["sheets"]
        [block] = sheet["items"]
        self.assertEqual(sheet["id"], "sheet1")
        self.assertEqual(block["anchor"], {"column": 1, "row": 1})
        self.assertEqual(block["span"], [0, len(data)])
        self.assertEqual([cell["value"] for cell in block["rows"][1]], [
            {"kind": "text", "value": "Tea"},
            {"kind": "number", "value": "2"},
        ])

    def test_unqualified_bar_is_data_and_json_bar_is_not_a_delimiter(self) -> None:
        for value in ("a│b", "a│ b", "a │b"):
            with self.subTest(value=value):
                unqualified = project_bytes(f"{value}\n".encode())
                self.assertEqual(unqualified["diagnostics"], [])
                self.assertEqual(
                    unqualified["workbook"]["sheets"][0]["items"][0]["rows"][0][0]["value"],
                    {"kind": "text", "value": value},
                )

        quoted_data = '"a │ b"\n'.encode()
        quoted = project_bytes(quoted_data)
        self.assertEqual(quoted["diagnostics"], [])
        self.assertEqual(quoted["workbook"]["sheets"], [
            {
                "id": "sheet1",
                "label": "Sheet 1",
                "span": [0, len(quoted_data)],
                "items": [{
                    "kind": "block",
                    "anchor": {"column": 1, "row": 1},
                    "span": [0, len(quoted_data)],
                    "body_span": [0, len(quoted_data)],
                    "rows": [[{
                        "source": {"span": [0, 9], "raw": '"a │ b"'},
                        "value": {"kind": "text", "value": "a │ b"},
                    }]],
                }],
            }
        ])

    def test_padding_edge_cells_json_strings_and_scalars(self) -> None:
        data = '\t│ " 7 " │ true │ 2026-08-22 │ \'=x │ "line\\ntext" │\n'.encode()
        projection = project_bytes(data)
        self.assertEqual(projection["diagnostics"], [], dump_projection(projection))
        row = projection["workbook"]["sheets"][0]["items"][0]["rows"][0]
        self.assertEqual([cell["value"] for cell in row], [
            {"kind": "blank"},
            {"kind": "text", "value": " 7 "},
            {"kind": "boolean", "value": True},
            {"kind": "date", "value": "2026-08-22"},
            {"kind": "text", "value": "=x"},
            {"kind": "text", "value": "line\ntext"},
            {"kind": "blank"},
        ])
        self.assertEqual(row[1]["source"], {"span": [5, 10], "raw": '" 7 "'})

    def test_ragged_and_malformed_aligned_rows_are_diagnosed(self) -> None:
        ragged = project_bytes("A │ B\nonly\n".encode())
        self.assertEqual(codes(ragged), ["MS1204"])
        malformed = project_bytes('"bad\\q" │ value\n'.encode())
        self.assertEqual(codes(malformed), ["MS1103"])

    def test_rfc_csv_quotes_shield_bars_but_malformed_quotes_do_not(self) -> None:
        for source, expected in [
            ('"a \\q │ b",c\n', "a \\q │ b"),
            ('"a │\nb",c\n', "a │\nb"),
        ]:
            csv = project_bytes(source.encode())
            self.assertEqual(csv["diagnostics"], [], dump_projection(csv))
            row = csv["workbook"]["sheets"][0]["items"][0]["rows"][0]
            self.assertEqual(len(row), 2)
            self.assertEqual(row[0]["value"], {"kind": "text", "value": expected})

        malformed = project_bytes('"bad │ B\n'.encode())
        self.assertEqual(codes(malformed), ["MS1103"])

    def test_lone_json_surrogate_is_a_bounded_aligned_diagnostic(self) -> None:
        projection = project_bytes('"\\ud800" │ B\n'.encode())
        self.assertEqual(codes(projection), ["MS1103"], dump_projection(projection))

    def test_aligned_rows_enforce_field_and_width_resource_caps(self) -> None:
        oversized_field = project_bytes(b"A \xe2\x94\x82 " + b"x" * (MAX_CSV_FIELD_BYTES + 1) + b"\n")
        self.assertEqual(codes(oversized_field), ["MS1102"])

        too_wide = project_bytes(("x │ " * MAX_CSV_FIELDS_PER_ROW + "x\n").encode())
        self.assertEqual(codes(too_wide), ["MS1102"])

    def test_bom_is_diagnosed_but_does_not_hide_aligned_signature(self) -> None:
        projection = project_bytes("\ufeffA │ B\n".encode())
        self.assertEqual(codes(projection), ["MS1002"])
        self.assertEqual(
            projection["workbook"]["sheets"][0]["items"][0]["rows"][0][0]["value"],
            {"kind": "text", "value": "\ufeffA"},
        )

    def test_lone_carriage_return_is_an_aligned_row_boundary(self) -> None:
        projection = project_bytes("A │ B\r1 │ 2\n".encode())

        self.assertEqual(codes(projection), ["MS1004"], dump_projection(projection))
        rows = projection["workbook"]["sheets"][0]["items"][0]["rows"]
        self.assertEqual(len(rows), 2)
        self.assertEqual([cell["value"] for cell in rows[1]], [
            {"kind": "number", "value": "1"},
            {"kind": "number", "value": "2"},
        ])

    def test_valid_csv_record_with_a_comma_declines_only_aligned_selection(self) -> None:
        projection = project_bytes("Last, First │ Age\nDoe, Jane │ 30\n".encode())
        self.assertEqual(projection["diagnostics"], [], dump_projection(projection))
        row = projection["workbook"]["sheets"][0]["items"][0]["rows"][0]
        self.assertEqual([cell["value"] for cell in row], [
            {"kind": "text", "value": "Last"},
            {"kind": "text", "value": " First │ Age"},
        ])

        quoted_aligned = project_bytes(
            '"Last, First" │ Age\n"Doe, Jane" │ 30\n'.encode()
        )
        self.assertEqual(
            quoted_aligned["diagnostics"], [], dump_projection(quoted_aligned)
        )
        quoted_row = quoted_aligned["workbook"]["sheets"][0]["items"][0]["rows"][0]
        self.assertEqual([cell["value"] for cell in quoted_row], [
            {"kind": "text", "value": "Last, First"},
            {"kind": "text", "value": "Age"},
        ])

        markdown = project_bytes(
            "Last, First | Age\n--- | ---\nDoe | 30\n".encode()
        )
        self.assertEqual(markdown["diagnostics"], [], dump_projection(markdown))
        markdown_row = markdown["workbook"]["sheets"][0]["items"][0]["rows"][0]
        self.assertEqual([cell["value"] for cell in markdown_row], [
            {"kind": "text", "value": "Last, First"},
            {"kind": "text", "value": "Age"},
        ])


class MarkdownTableTests(unittest.TestCase):
    def test_header_is_data_and_delimiter_is_source_metadata(self) -> None:
        source = (
            "| Name | Qty | Note |\n"
            "| :--- | ---: | :---: |\n"
            "| Tea | 2 | **hot** |\n"
            "| A\\|B | 3 | `x\\|y` |\n"
        ).encode()
        projection = project_bytes(source)
        self.assertEqual(projection["diagnostics"], [], dump_projection(projection))
        rows = projection["workbook"]["sheets"][0]["items"][0]["rows"]
        self.assertEqual(len(rows), 3)
        self.assertEqual([cell["value"] for cell in rows[0]], [
            {"kind": "text", "value": "Name"},
            {"kind": "text", "value": "Qty"},
            {"kind": "text", "value": "Note"},
        ])
        self.assertEqual(rows[1][1]["value"], {"kind": "number", "value": "2"})
        self.assertEqual(rows[2][0]["value"], {"kind": "text", "value": "A|B"})
        self.assertEqual(rows[2][2]["value"], {"kind": "text", "value": "`x|y`"})

    def test_signature_is_strict_and_later_rows_never_fall_back(self) -> None:
        for source in [
            "A | B\nordinary prose\n",
            "| A |\n| --- |\n",
            "A | B\n-- | ---\n",
        ]:
            projection = project_bytes(source.encode())
            rows = projection["workbook"]["sheets"][0]["items"][0]["rows"]
            self.assertEqual(len(rows[0]), 1, source)

        ragged = project_bytes(b"A | B\n--- | ---\nonly one\n")
        self.assertEqual(codes(ragged), ["MS1204"])

    def test_borders_escapes_and_lone_cr_match_the_reference(self) -> None:
        projection = project_bytes(b"| A | B |\r| --- | --- |\r| \\\\ | C:\\\\tmp\\|x |\n")
        self.assertEqual(codes(projection), ["MS1004", "MS1004"], dump_projection(projection))
        rows = projection["workbook"]["sheets"][0]["items"][0]["rows"]
        self.assertEqual(rows[1][0]["value"], {"kind": "text", "value": "\\"})
        self.assertEqual(rows[1][1]["value"], {"kind": "text", "value": "C:\\tmp|x"})

    def test_markdown_width_limit_is_bounded(self) -> None:
        header = "x | " * MAX_CSV_FIELDS_PER_ROW + "x\n"
        delimiter = "--- | " * MAX_CSV_FIELDS_PER_ROW + "---\n"
        projection = project_bytes((header + delimiter).encode())
        self.assertEqual(codes(projection), ["MS1102"])

class ByteLevelTests(unittest.TestCase):
    def test_core_directives_require_literal_space_separators(self) -> None:
        cases = {
            "after directive name": (
                b"#!marksheet 0.1\n@sheet\ts \"S\"\n",
                "sheets",
                [],
            ),
            "between arguments": (
                b"#!marksheet 0.1\n@sheet s\t\"S\"\n",
                "sheets",
                [],
            ),
            "around book property equals": (
                b"#!marksheet 0.1\n@book locale\t=\t\"en-US\"\n",
                "book",
                None,
            ),
            "around style property value": (
                b"#!marksheet 0.1\n@style header bold=\ttrue\n",
                "styles",
                [],
            ),
            "around name equals": (
                b"#!marksheet 0.1\n@name selected\t=\ts!A1\n",
                "names",
                [],
            ),
        }
        for description, (data, collection, empty) in cases.items():
            with self.subTest(description=description):
                projection = project_bytes(data)
                self.assertTrue(projection["diagnostics"], dump_projection(projection))
                if collection == "book":
                    self.assertEqual(projection["workbook"][collection]["properties"], {})
                else:
                    self.assertEqual(projection["workbook"][collection], empty)

    def test_literal_space_controls_and_formula_remainder_are_preserved(self) -> None:
        data = (
            b'#!marksheet 0.1\n@book locale="en-US"\n'
            b"@style header bold=true\n@name selected = s!A1\n"
            b'@sheet s "S"\n@block A1 csv\n,\n@end\n'
            b"@fill A1 =SUM(\t1,2)\n"
        )
        projection = project_bytes(data)

        self.assertEqual(projection["diagnostics"], [])
        self.assertEqual(projection["workbook"]["book"]["properties"], {"locale": "en-US"})
        self.assertEqual(projection["workbook"]["styles"][0]["id"], "header")
        self.assertEqual(projection["workbook"]["names"][0]["id"], "selected")
        fill = projection["workbook"]["sheets"][0]["items"][1]
        self.assertEqual(fill["formula"], "=SUM(\t1,2)")

    def test_tabs_inside_structured_headers_and_json_escapes_are_preserved(self) -> None:
        data = (
            b'#!marksheet 0.1\n@book locale="\\t"\n'
            b"@style bold bold=true\n@name selected = costs[Unit\tCost]\n"
            b'@sheet s "S"\n@table costs A1 csv\nUnit\tCost\n\n@end\n'
            b"@fill costs[Unit\tCost] =\t1\n@apply costs[Unit\tCost] bold\n"
        )
        projection = project_bytes(data)

        self.assertEqual(projection["diagnostics"], [])
        self.assertEqual(projection["workbook"]["book"]["properties"]["locale"], "\t")
        self.assertEqual(projection["workbook"]["names"][0]["target"], "costs[Unit\tCost]")
        sheet_items = projection["workbook"]["sheets"][0]["items"]
        self.assertEqual(sheet_items[1]["target"], "costs[Unit\tCost]")
        self.assertEqual(sheet_items[1]["formula"], "=\t1")
        self.assertEqual(sheet_items[2]["target"], "costs[Unit\tCost]")

    def test_escaped_closing_bracket_targets_match_core_resolution(self) -> None:
        data = (
            b"#!marksheet 0.1\n@style bold bold=true\n"
            b"@name selected = costs[A]]B]\n"
            b'@sheet s "S"\n@table costs A1 csv\nA]B\n\n@end\n'
            b"@fill costs[A]]B] =1\n@apply costs[A]]B] bold\n"
        )
        projection = project_bytes(data)

        self.assertEqual(projection["diagnostics"], [], dump_projection(projection))
        self.assertEqual(projection["workbook"]["names"][0]["target"], "costs[A]]B]")
        items = projection["workbook"]["sheets"][0]["items"]
        self.assertEqual(items[1]["target"], "costs[A]]B]")
        self.assertEqual(items[2]["target"], "costs[A]]B]")

    def test_unescaped_closing_brackets_remain_invalid_targets(self) -> None:
        cases = {
            b"@name selected = costs[A]B]\n": "MS2101",
            b"@fill costs[A]B] =1\n": "MS2102",
        }
        for directive, code in cases.items():
            with self.subTest(directive=directive):
                if directive.startswith(b"@name"):
                    data = directive + b'@sheet s "S"\n@table costs A1 csv\nA]B\n\n@end\n'
                else:
                    data = b'@sheet s "S"\n@table costs A1 csv\nA]B\n\n@end\n' + directive
                projection = project_bytes(b"#!marksheet 0.1\n" + data)
                self.assertEqual(codes(projection), [code], dump_projection(projection))

    def test_apply_table_targets_resolve_only_within_their_sheet(self) -> None:
        valid = project_bytes(
            b"#!marksheet 0.1\n@style header bold=true\n"
            b'@sheet first "First"\n'
            b"@apply owned[Value] header\n"
            b"@apply owned[#Headers] header\n"
            b"@apply owned[#Data] header\n"
            b"@table owned A1 csv\nValue\nitem\n@end\n"
        )
        self.assertEqual(valid["diagnostics"], [], dump_projection(valid))

        cases = {
            b"@apply absent[Value] header\n": "missing table",
            b"@apply owned[Missing] header\n": "missing header",
            b'@sheet second "Second"\n@apply owned[Value] header\n': "cross-sheet table",
        }
        for suffix, description in cases.items():
            with self.subTest(description=description):
                projection = project_bytes(
                    b"#!marksheet 0.1\n@style header bold=true\n"
                    b'@sheet first "First"\n@table owned A1 csv\nValue\nitem\n@end\n'
                    + suffix
                )
                self.assertEqual(codes(projection), ["MS2102"], dump_projection(projection))
                apply_items = [
                    item
                    for sheet in projection["workbook"]["sheets"]
                    for item in sheet["items"]
                    if item["kind"] == "apply"
                ]
                self.assertEqual(len(apply_items), 1, dump_projection(projection))

    def test_malformed_apply_targets_are_rejected_before_item_projection(self) -> None:
        for target in (b"foo", b"owned[]", b"owned[A]B]"):
            with self.subTest(target=target):
                projection = project_bytes(
                    b"#!marksheet 0.1\n@style header bold=true\n"
                    b'@sheet s "S"\n@apply ' + target + b" header\n"
                )
                self.assertEqual(codes(projection), ["MS2102"], dump_projection(projection))
                self.assertEqual(projection["workbook"]["sheets"][0]["items"], [])

    def test_apply_target_diagnostic_does_not_hide_style_diagnostic(self) -> None:
        projection = project_bytes(
            b"#!marksheet 0.1\n@sheet s "
            b'"S"\n@apply absent[Missing] unknown\n'
        )
        self.assertEqual(codes(projection), ["MS2102", "MS2102"], dump_projection(projection))

    def test_name_target_trailing_tab_is_structural(self) -> None:
        projection = project_bytes(
            b'#!marksheet 0.1\n@name selected = s!A1\t\n@sheet s "S"\n'
        )
        self.assertEqual(codes(projection), ["MS1101"])

    def test_tab_invalid_csv_headers_consume_their_bodies(self) -> None:
        cases = [
            (
                b'#!marksheet 0.1\n@sheet s "S"\n'
                b"@block A1\tcsv\n@sheet leaked Leaked\n@end\n",
                ["MS1101"],
                ["s"],
            ),
            (
                b'#!marksheet 0.1\n@sheet s "S"\n'
                b"@block\tA1 csv\n@sheet leaked Leaked\n@end\n",
                ["MS1202"],
                ["s"],
            ),
            (
                b'#!marksheet 0.1\n@sheet s "S"\n'
                b"@table costs C1\tcsv\nCost\n@end\n",
                ["MS1101"],
                ["s"],
            ),
            (
                b'#!marksheet 0.1\n@sheet s "S"\n'
                b"@table\tcosts C1 csv\nCost\n@end\n",
                ["MS1201"],
                ["s"],
            ),
            (
                b'#!marksheet 0.1\n@sheet s "S"\n'
                b"@block A1 csv\t\nblock body\n@end\n",
                ["MS1101"],
                ["s"],
            ),
            (
                b'#!marksheet 0.1\n@sheet s "S"\n'
                b"@table costs C1 csv\t\nCost\n@end\n",
                ["MS1101"],
                ["s"],
            ),
            (
                b'#!marksheet 0.1\n@sheet s "S"\n'
                b'@block A1 csv\t\n"unterminated\n@sheet leaked Leaked\n@end\n',
                ["MS1101", "MS1102"],
                ["s"],
            ),
            (
                b'#!marksheet 0.1\n@sheet s "S"\n'
                b'@table costs C1 csv\t\n"unterminated\n@sheet leaked Leaked\n@end\n',
                ["MS1101", "MS1102"],
                ["s"],
            ),
        ]
        for data, expected_codes, sheet_ids in cases:
            with self.subTest(data=data):
                projection = project_bytes(data)
                self.assertEqual(codes(projection), expected_codes)
                header_start = max(data.find(b"@block"), data.find(b"@table"))
                header_end = data.index(b"\n", header_start)
                self.assertEqual(
                    [diagnostic["span"] for diagnostic in projection["diagnostics"]],
                    [[header_start, header_end]] * len(expected_codes),
                )
                self.assertEqual(
                    [sheet["id"] for sheet in projection["workbook"]["sheets"]], sheet_ids
                )
                self.assertEqual(projection["workbook"]["sheets"][0]["items"], [])

    def test_malformed_book_tab_keeps_rust_origin_and_default_settings(self) -> None:
        data = b'#!marksheet 0.1\n@book\tlocale="x"\n@sheet s "S"\n'
        projection = project_bytes(data)

        self.assertEqual(codes(projection), ["MS1101"])
        self.assertEqual(
            projection["workbook"]["book"],
            {"span": [16, 32], "properties": {"locale": "en-US"}},
        )
        self.assertEqual(
            projection["workbook"]["settings"],
            {"locale": "en-US", "timezone": "UTC", "formula_profile": "portable-a1@1"},
        )

    def test_malformed_book_tab_recovers_later_literal_space_properties(self) -> None:
        data = b'#!marksheet 0.1\n@book\tlocale="x" timezone="Mars"\n@sheet s "S"\n'
        projection = project_bytes(data)

        self.assertEqual(codes(projection), ["MS1101"])
        self.assertEqual(
            projection["workbook"]["book"],
            {
                "span": [16, 48],
                "properties": {"locale": "en-US", "timezone": "Mars"},
            },
        )
        self.assertEqual(
            projection["workbook"]["settings"],
            {"locale": "en-US", "timezone": "Mars", "formula_profile": "portable-a1@1"},
        )

    def test_malformed_book_property_value_rejects_the_whole_property_list(self) -> None:
        cases = [
            b'#!marksheet 0.1\n@book timezone="Mars" \tlocale="unterminated\n@sheet s "S"\n',
            b'#!marksheet 0.1\n@book timezone="Mars" \tlocale="\\q"\n@sheet s "S"\n',
            b'#!marksheet 0.1\n@book timezone="Mars" \tlocale="\\ud800"\n@sheet s "S"\n',
            b'#!marksheet 0.1\n@book timezone="Mars" \tlocale="\\udc00"\n@sheet s "S"\n',
        ]
        for data in cases:
            with self.subTest(data=data):
                projection = project_bytes(data)
                self.assertEqual(codes(projection), ["MS1101"])
                self.assertEqual(
                    projection["workbook"]["settings"],
                    {"locale": "en-US", "timezone": "UTC", "formula_profile": "portable-a1@1"},
                )
                self.assertEqual(
                    projection["workbook"]["book"]["properties"],
                    {"locale": "en-US", "timezone": "UTC"},
                )

    def test_malformed_book_property_recovery_accepts_valid_surrogate_pairs(self) -> None:
        projection = project_bytes(
            b'#!marksheet 0.1\n@book timezone="Mars" \tlocale="\\ud800\\udc00"\n@sheet s "S"\n'
        )

        self.assertEqual(codes(projection), ["MS1101"])
        self.assertEqual(
            projection["workbook"]["settings"],
            {"locale": "en-US", "timezone": "Mars", "formula_profile": "portable-a1@1"},
        )


class PropertyProvenanceTests(unittest.TestCase):
    def test_book_property_provenance_ignores_json_string_substrings(self) -> None:
        cases = [
            (
                b'#!marksheet 0.1\n@book locale="en-GB" timezone="Europe/London" '
                b'formula-profile="portable-a1@1"\n@sheet s "S"\n',
                {"locale": "en-GB", "timezone": "Europe/London", "formula-profile": "portable-a1@1"},
                [],
            ),
            (
                b'#!marksheet 0.1\n@book timezone="UTC locale=bogus"\n@sheet s "S"\n',
                {"timezone": "UTC locale=bogus"},
                [],
            ),
            (
                b'#!marksheet 0.1\n@book timezone="UTC \\" locale=bogus"\n@sheet s "S"\n',
                {"timezone": 'UTC " locale=bogus'},
                [],
            ),
            (
                b'#!marksheet 0.1\n@book\tlocale="x" timezone="Mars"\n@sheet s "S"\n',
                {"locale": "en-US", "timezone": "Mars"},
                ["MS1101"],
            ),
        ]

        for source, expected, expected_codes in cases:
            with self.subTest(source=source):
                projection = project_bytes(source)
                self.assertEqual(projection["workbook"]["book"]["properties"], expected)
                self.assertEqual(codes(projection), expected_codes, dump_projection(projection))

    def test_book_properties_require_json_strings(self) -> None:
        valid = project_bytes(
            b'#!marksheet 0.1\n@book locale="en-GB" timezone="Europe/London" '
            b'formula-profile="portable-a1@1"\n@sheet s "S"\n'
        )
        self.assertEqual(valid["diagnostics"], [], dump_projection(valid))
        self.assertEqual(
            valid["workbook"]["settings"],
            {"locale": "en-GB", "timezone": "Europe/London", "formula_profile": "portable-a1@1"},
        )

        for property_value in (b"locale=foo", b"timezone=true", b"formula-profile=1"):
            with self.subTest(property_value=property_value):
                projection = project_bytes(
                    b"#!marksheet 0.1\n@book " + property_value + b'\n@sheet s "S"\n'
                )
                self.assertEqual(codes(projection), ["MS1101"], dump_projection(projection))
                self.assertEqual(
                    projection["workbook"]["settings"],
                    {"locale": "en-US", "timezone": "UTC", "formula_profile": "portable-a1@1"},
                )

        multiple_invalid = project_bytes(
            b'#!marksheet 0.1\n@book locale=foo timezone=true formula-profile=1\n@sheet s "S"\n'
        )
        self.assertEqual(codes(multiple_invalid), ["MS1101"], dump_projection(multiple_invalid))

        mixed_invalid = project_bytes(
            b'#!marksheet 0.1\n@book locale=foo locale="x"\n@sheet s "S"\n'
        )
        self.assertEqual(codes(mixed_invalid), ["MS1101"], dump_projection(mixed_invalid))

    def test_style_properties_require_their_specified_primitive_spellings(self) -> None:
        valid = project_bytes(
            b'#!marksheet 0.1\n@style st bold=true fill="#112233" font-size=11 '
            b'align=left valign=top number=currency decimals=2 currency="USD"\n@sheet s "S"\n'
        )
        self.assertEqual(valid["diagnostics"], [], dump_projection(valid))
        self.assertEqual(
            valid["workbook"]["styles"][0]["properties"],
            {
                "bold": True,
                "fill": "#112233",
                "font-size": 11.0,
                "align": "left",
                "valign": "top",
                "number": "currency",
                "decimals": 2.0,
                "currency": "USD",
            },
        )

        cases = {
            b'align="left"': {},
            b'valign="top"': {},
            b'number="currency" currency="USD"': {"currency": "USD"},
            b'bold="true"': {},
            b'fill=red': {},
            b'font-size="11"': {},
            b'decimals="2"': {},
            b'currency=usd': {},
        }
        for properties, expected in cases.items():
            with self.subTest(properties=properties):
                projection = project_bytes(
                    b"#!marksheet 0.1\n@style st " + properties + b'\n@sheet s "S"\n'
                )
                self.assertEqual(codes(projection), ["MS2201"], dump_projection(projection))
                self.assertEqual(projection["workbook"]["styles"][0]["properties"], expected)

    def test_invalid_properties_recover_without_discarding_valid_book_or_style_values(self) -> None:
        book = project_bytes(
            b'#!marksheet 0.1\n@book locale=foo timezone="Mars"\n@sheet s "S"\n'
        )
        self.assertEqual(codes(book), ["MS1101"], dump_projection(book))
        self.assertEqual(
            book["workbook"]["settings"],
            {"locale": "en-US", "timezone": "Mars", "formula_profile": "portable-a1@1"},
        )
        self.assertEqual(
            book["workbook"]["book"]["properties"],
            {"locale": "en-US", "timezone": "Mars"},
        )

        style = project_bytes(
            b'#!marksheet 0.1\n@style st bold=true align="left" valign=top '
            b'number="currency" currency="USD" decimals=2\n@sheet s "S"\n'
        )
        self.assertEqual(codes(style), ["MS2201"], dump_projection(style))
        self.assertEqual(
            style["workbook"]["styles"][0]["properties"],
            {"bold": True, "valign": "top", "currency": "USD", "decimals": 2.0},
        )

    def test_whitespace_invalid_declarations_reserve_identifiers_like_rust(self) -> None:
        name = project_bytes(
            b'#!marksheet 0.1\n@name n = s!A1\t\n@name n = s!A1\n@sheet s "S"\n'
        )
        self.assertEqual(codes(name), ["MS1101", "MS1301"])
        self.assertEqual(
            [diagnostic["span"] for diagnostic in name["diagnostics"]],
            [[16, 31], [32, 46]],
        )
        self.assertEqual(name["workbook"]["names"], [])

        style = project_bytes(
            b'#!marksheet 0.1\n@style x bold=\ttrue\n@style x bold=true\n@sheet s "S"\n'
        )
        self.assertEqual(codes(style), ["MS1101", "MS1301"])
        self.assertEqual(
            [diagnostic["span"] for diagnostic in style["diagnostics"]],
            [[16, 35], [36, 54]],
        )
        self.assertEqual(style["workbook"]["styles"], [])

    def test_extension_payload_tabs_remain_opaque(self) -> None:
        data = b'#!marksheet 0.1\n@extension demo@1 "opaque"\n\tpayload\n@end\n'
        projection = project_bytes(data)

        self.assertEqual(codes(projection), ["MS3103"])
        extension = projection["workbook"]["extensions"][0]
        self.assertEqual(extension["payload"]["byte_length"], len(b"\tpayload\n"))

    def test_header_like_comments_after_the_version_header_are_not_duplicates(self) -> None:
        data = b'#!marksheet 0.1\n#!marksheet note\n#!marksheet 0.1\n@sheet main "Main"\n@block A1 csv\nRetained\n@end\n'
        projection = project_bytes(data)

        self.assertNotIn("MS1001", codes(projection))
        self.assertEqual([sheet["id"] for sheet in projection["workbook"]["sheets"]], ["main"])

    def test_bom_invalid_utf8_and_bare_cr_are_diagnosed(self) -> None:
        bom = project_bytes(b"\xef\xbb\xbf#!marksheet 0.1\n@sheet s \"S\"\n")
        self.assertIn("MS1002", codes(bom))
        invalid_utf8 = project_bytes(b"#!marksheet 0.1\n@sheet s \"\xff\"\n")
        self.assertEqual(codes(invalid_utf8), ["MS1003"])
        # Invalid UTF-8 withholds the semantic model rather than projecting a
        # partially decoded workbook, matching the reference parser.
        self.assertEqual(invalid_utf8["workbook"]["sheets"], [])
        bare_cr = project_bytes(b"#!marksheet 0.1\r@sheet s \"S\"\n")
        self.assertIn("MS1101", codes(bare_cr))

    def test_invalid_utf8_after_the_line_cap_keeps_its_own_span(self) -> None:
        prefix = b"x\n" * MAX_PHYSICAL_LINES
        projection = project_bytes(prefix + b"bad\xff\n")
        diagnostic = next(
            item for item in projection["diagnostics"] if item["code"] == "MS1003"
        )
        self.assertEqual(diagnostic["span"], [len(prefix), len(prefix) + 4])

    def test_csv_quoted_end_and_multiline_do_not_terminate_the_block(self) -> None:
        data = (
            b'#!marksheet 0.1\r\n@sheet s "S"\r\n@block A1 csv\r\n'
            b'"@end","one\r\ntwo"\r\n@end\r\n'
        )
        projection = project_bytes(data)
        block = projection["workbook"]["sheets"][0]["items"][0]
        self.assertEqual(block["rows"][0][0]["value"], {"kind": "text", "value": "@end"})
        self.assertEqual(block["rows"][0][1]["value"], {"kind": "text", "value": "one\ntwo"})
        self.assertEqual(block["rows"][0][1]["source"]["raw"], '"one\r\ntwo"')
        self.assertEqual({line["ending"] for line in projection["source"]["physical_lines"]}, {"crlf"})

    def test_extension_payload_is_bounded_by_its_physical_terminator(self) -> None:
        data = b'#!marksheet 0.1\n@sheet s "S"\n@extension demo@1 "x"\nkey=value\n@end\n'
        projection = project_bytes(data)
        extension = projection["workbook"]["extensions"][0]
        self.assertEqual(extension["payload"]["byte_length"], len(b"key=value\n"))
        self.assertIn("MS3103", codes(projection))

    def test_rejected_sheet_unterminated_extension_keeps_scanner_and_header_errors(self) -> None:
        data = (
            b'#!marksheet 0.1\n@sheet first "First"\n@sheet broken Broken\n'
            b'@extension "demo@1" "x"\npayload\n'
        )
        projection = project_bytes(data)
        self.assertEqual(codes(projection), ["MS1101", "MS1101", "MS1201"])
        self.assertEqual([sheet["id"] for sheet in projection["workbook"]["sheets"]], ["first"])

        valid_header = (
            b'#!marksheet 0.1\n@sheet first "First"\n@sheet broken Broken\n'
            b'@extension demo@1 "x"\npayload\n'
        )
        self.assertEqual(codes(project_bytes(valid_header)), ["MS1101", "MS1101"])

    def test_extension_declaration_uniqueness_and_registry_policy(self) -> None:
        data = (
            b'#!marksheet 0.1\n@use charts@1\n@require charts@2\n@require risk@1\n'
            b'@sheet s "S"\n@extension chart@1 "orphan"\n@end\n'
        )
        projection = project_bytes(data)
        self.assertIn("MS1301", codes(projection))
        self.assertIn("MS3101", codes(projection))
        self.assertIn("MS3102", codes(projection))
        self.assertIn("MS3103", codes(projection))
        self.assertFalse(projection["completeness"]["calculation_complete"])
        supported = project_bytes(data, available_extensions=["charts@1", "risk@1"])
        self.assertNotIn("MS3101", codes(supported))
        self.assertNotIn("MS3102", codes(supported))

    def test_duplicate_extension_is_rejected_without_duplicate_unknown_warning(self) -> None:
        data = (
            b'#!marksheet 0.1\n@sheet s "S"\n'
            b'@extension demo@1 "instance"\nfirst\n@end\n'
            b'@extension demo@1 "instance"\nsecond\n@end\n'
        )
        projection = project_bytes(data)

        self.assertEqual(codes(projection), ["MS3103", "MS1301"])
        self.assertEqual(len(projection["workbook"]["extensions"]), 1)
        self.assertEqual(projection["workbook"]["extensions"][0]["name"], "instance")

    def test_same_extension_instance_is_valid_on_different_sheets(self) -> None:
        data = (
            b'#!marksheet 0.1\n@sheet first "First"\n'
            b'@extension demo@1 "instance"\none\n@end\n'
            b'@sheet second "Second"\n'
            b'@extension demo@1 "instance"\ntwo\n@end\n'
        )
        projection = project_bytes(data)

        self.assertNotIn("MS1301", codes(projection))
        self.assertEqual(codes(projection).count("MS3103"), 2)
        self.assertEqual(len(projection["workbook"]["extensions"]), 2)

    def test_workbook_extension_does_not_collide_with_sheet_named_workbook(self) -> None:
        data = (
            b'#!marksheet 0.1\n@extension demo@1 "instance"\nbook\n@end\n'
            b'@sheet workbook "Workbook"\n'
            b'@extension demo@1 "instance"\nsheet\n@end\n'
        )
        projection = project_bytes(data)

        self.assertNotIn("MS1301", codes(projection))
        self.assertEqual(codes(projection).count("MS3103"), 2)
        self.assertEqual(
            [extension["scope"] for extension in projection["workbook"]["extensions"]],
            ["workbook", "workbook"],
        )

    def test_name_identifiers_reject_unbounded_address_shapes_but_keep_invalid_a1_rows(self) -> None:
        data = (
            b'#!marksheet 0.1\n'
            b'@name a1 = s!A1\n'
            b'@name r1c1 = s!A1\n'
            b'@name a18446744073709551616 = s!A1\n'
            b'@name zzzzzzzzzzzzzz1 = s!A1\n'
            b'@name a0 = s!A1\n'
            b'@name a01 = s!A1\n'
            b'@sheet s "S"\n@block A1 csv\nvalue\n@end\n'
        )
        projection = project_bytes(data)

        self.assertEqual(codes(projection), ["MS1201"] * 4)
        self.assertEqual([name["id"] for name in projection["workbook"]["names"]], ["a0", "a01"])

    def test_oversized_r1c1_name_is_still_an_address_shape(self) -> None:
        digits = b"9" * 5000
        data = (
            b'#!marksheet 0.1\n@name r'
            + digits
            + b'c1 = s!A1\n@sheet s "S"\n@block A1 csv\nvalue\n@end\n'
        )
        projection = project_bytes(data)

        self.assertEqual(codes(projection), ["MS1201"])

    def test_coordinate_bounds_and_authored_blank_are_distinct(self) -> None:
        data = b'#!marksheet 0.1\n@sheet s "S"\n@block ZZZZ1000000 csv\n,\n@end\n'
        projection = project_bytes(data)
        block = projection["workbook"]["sheets"][0]["items"][0]
        self.assertEqual(block["anchor"], {"column": 475254, "row": 1000000})
        self.assertEqual(block["rows"][0][0]["value"], {"kind": "blank"})
        self.assertEqual(block["rows"][0][1]["value"], {"kind": "blank"})
        overflow = project_bytes(
            b'#!marksheet 0.1\n@sheet s "S"\n@block A18446744073709551616 csv\nx\n@end\n'
        )
        self.assertIn("MS1202", codes(overflow))

    def test_hostile_numeric_tokens_are_rejected_without_integer_conversion_failures(self) -> None:
        coordinate = (
            b'#!marksheet 0.1\n@sheet s "S"\n@block A'
            + b"9" * 5000
            + b" csv\nx\n@end\n"
        )
        self.assertEqual(codes(project_bytes(coordinate)), ["MS1202"])
        extension = b'#!marksheet 0.1\n@use x@' + b"9" * 5000 + b'\n@sheet s "S"\n'
        self.assertEqual(codes(project_bytes(extension)), ["MS1101"])
        geometry = b'#!marksheet 0.1\n@sheet s "S"\n@column ' + b"A" * 5000 + b" width=1\n"
        self.assertEqual(codes(project_bytes(geometry)), ["MS1202"])

    def test_explicit_input_token_csv_and_diagnostic_caps_are_visible(self) -> None:
        oversized_input = b"x" * (MAX_INPUT_BYTES + 1)
        self.assertEqual(codes(project_bytes(oversized_input)), ["MS1101"])

        oversized_token = b'#!marksheet 0.1\n@sheet s "' + b"x" * (MAX_TOKEN_BYTES + 1) + b'"\n'
        self.assertEqual(codes(project_bytes(oversized_token)), ["MS1101"])

        oversized_field = b'#!marksheet 0.1\n@sheet s "S"\n@block A1 csv\n' + b"x" * (MAX_CSV_FIELD_BYTES + 1) + b"\n@end\n"
        self.assertIn("MS1102", codes(project_bytes(oversized_field)))

        oversized_field_count = (
            b'#!marksheet 0.1\n@sheet s "S"\n@block A1 csv\n'
            + b"," * MAX_CSV_FIELDS_PER_ROW
            + b"\n@end\n"
        )
        self.assertIn("MS1102", codes(project_bytes(oversized_field_count)))

        oversized_rows = b'#!marksheet 0.1\n@sheet s "S"\n@block A1 csv\n' + b"x\n" * (MAX_CSV_ROWS + 1) + b"@end\n"
        self.assertIn("MS1102", codes(project_bytes(oversized_rows)))

        noisy = b"#!marksheet 0.1" + b"\r" * (MAX_DIAGNOSTICS + 64)
        diagnostics = project_bytes(noisy)["diagnostics"]
        self.assertEqual(len(diagnostics), MAX_DIAGNOSTICS)
        self.assertEqual(diagnostics[-1]["code"], "MS1101")

    def test_spans_are_utf8_byte_offsets_not_character_offsets(self) -> None:
        data = '#!marksheet 0.1\n@sheet s "S"\n@block A1 csv\né\n@end\n'.encode("utf-8")
        projection = project_bytes(data)
        field = projection["workbook"]["sheets"][0]["items"][0]["rows"][0][0]
        self.assertEqual(field["source"]["raw"], "é")
        self.assertEqual(field["source"]["span"], [len(data) - len(b"\xc3\xa9\n@end\n"), len(data) - len(b"\n@end\n")])

    def test_projection_is_json_deterministic(self) -> None:
        data = (ROOT / "tests" / "conformance" / "valid" / "all_core.ms").read_bytes()
        self.assertEqual(dump_projection(project_bytes(data)), dump_projection(project_bytes(data)))
        json.loads(dump_projection(project_bytes(data)))


if __name__ == "__main__":
    unittest.main()
