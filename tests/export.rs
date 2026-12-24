use assert_cmd::prelude::*;
use std::fs;
use std::io::Write;
use std::process::Command;
use tempfile::tempdir;

#[test]
fn test_export_command() {
    let dir = tempdir().unwrap();
    let out_dir = dir.path().join("output");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_xcsv"));

    // Create a dummy xlsx file
    let xlsx_path = dir.path().join("input.xlsx");
    let mut zip = zip::ZipWriter::new(fs::File::create(&xlsx_path).unwrap());
    let options =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);

    zip.start_file("xl/_rels/workbook.xml.rels", options)
        .unwrap();
    zip.write_all(br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
    <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
</Relationships>"#).unwrap();

    zip.start_file("xl/workbook.xml", options).unwrap();
    zip.write_all(br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
    <sheets>
        <sheet name="Sheet1" sheetId="1" r:id="rId1"/>
    </sheets>
</workbook>"#).unwrap();

    zip.start_file("xl/worksheets/sheet1.xml", options).unwrap();
    zip.write_all(
        br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
    <sheetData>
        <row r="1">
            <c r="A1" t="s"><v>0</v></c>
            <c r="B1" t="s"><v>1</v></c>
        </row>
        <row r="2">
            <c r="A2"><v>10.123</v></c>
            <c r="B2"><v>-20.456</v></c>
        </row>
    </sheetData>
</worksheet>"#,
    )
    .unwrap();

    zip.start_file("xl/sharedStrings.xml", options).unwrap();
    zip.write_all(
        br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="2" uniqueCount="2">
    <si><t>origin_latitude</t></si>
    <si><t>origin_longitude</t></si>
</sst>"#,
    )
    .unwrap();

    zip.finish().unwrap();

    cmd.arg(&xlsx_path)
        .arg("export")
        .arg("--out-dir")
        .arg(&out_dir);
    cmd.assert().success();

    let csv_path = out_dir.join("sheet1.csv");
    let csv_content = fs::read_to_string(csv_path).unwrap();
    let expected_content = "origin_latitude,origin_longitude\n10.123,-20.456\n";
    assert_eq!(csv_content, expected_content);
}

#[test]
fn export_keeps_sheets_with_colliding_filenames() {
    let dir = tempdir().unwrap();
    let input = dir.path().join("book.xlsx");
    let mut zip = zip::ZipWriter::new(fs::File::create(&input).unwrap());
    let options = zip::write::SimpleFileOptions::default();
    let names = ["Sales Report", "Sales_Report", "Sales_Report_2"];
    let sheets: String = names
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let n = i + 1;
            format!(r#"<sheet name="{name}" sheetId="{n}" r:id="rId{n}"/>"#)
        })
        .collect();
    let rels: String = (1..=names.len())
        .map(|n| format!(r#"<Relationship Id="rId{n}" Target="worksheets/sheet{n}.xml"/>"#))
        .collect();
    zip.start_file("xl/workbook.xml", options).unwrap();
    write!(zip, r#"<workbook xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets>{sheets}</sheets></workbook>"#).unwrap();
    zip.start_file("xl/_rels/workbook.xml.rels", options)
        .unwrap();
    write!(zip, "<Relationships>{rels}</Relationships>").unwrap();
    for n in 1..=names.len() {
        zip.start_file(format!("xl/worksheets/sheet{n}.xml"), options)
            .unwrap();
        write!(zip, r#"<worksheet><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>id</t></is></c></row><row r="2"><c r="A2"><v>{n}</v></c></row></sheetData></worksheet>"#).unwrap();
    }
    zip.finish().unwrap();

    let cli_dir = dir.path().join("cli");
    Command::new(env!("CARGO_BIN_EXE_xcsv"))
        .arg(&input)
        .arg("export")
        .arg("--out-dir")
        .arg(&cli_dir)
        .assert()
        .success();
    let lib_dir = dir.path().join("lib");
    fs::create_dir(&lib_dir).unwrap();
    let paths = libxcsv::export_xlsx_to_path(&input, &lib_dir, b',').unwrap();
    let expected = [
        ("sales_report.csv", 1),
        ("sales_report_3.csv", 2),
        ("sales_report_2.csv", 3),
    ];
    assert_eq!(paths, expected.map(|(name, _)| lib_dir.join(name)));
    for out in [&cli_dir, &lib_dir] {
        assert_eq!(fs::read_dir(out).unwrap().count(), 3);
        for (name, value) in expected {
            assert_eq!(
                fs::read_to_string(out.join(name)).unwrap(),
                format!("id\n{value}\n")
            );
        }
    }
}
