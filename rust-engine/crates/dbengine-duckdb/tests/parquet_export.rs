//! A Parquet file written by `engine-export` read back by DuckDB, a reader that shares no code with the writer: the
//! column types it reports and the values it reads are the ones the export meant.

use engine_export::{ExportCell, ParquetCompression, ParquetType, TableExporter};

fn written(compression: ParquetCompression) -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("export.parquet");
    let columns = vec![
        ("b".to_string(), ParquetType::Bool),
        ("i".to_string(), ParquetType::Int64),
        ("f".to_string(), ParquetType::Float64),
        ("d".to_string(), ParquetType::Decimal { precision: 10, scale: 2 }),
        ("dt".to_string(), ParquetType::Date),
        ("ts".to_string(), ParquetType::Timestamp { utc: false }),
        ("tz".to_string(), ParquetType::Timestamp { utc: true }),
        ("bin".to_string(), ParquetType::Binary),
        ("s".to_string(), ParquetType::Text),
    ];
    let mut exporter = TableExporter::create_parquet(&path, columns, compression).unwrap();
    exporter
        .write_cells(&[
            ExportCell::Bool(true),
            ExportCell::Number("-42"),
            ExportCell::Number("2.5"),
            ExportCell::Number("-1234.50"),
            ExportCell::Text("2024-02-29"),
            ExportCell::Text("2024-02-29 13:14:15.123456"),
            ExportCell::Text("2024-02-29 13:14:15+02:00"),
            ExportCell::Text("0x00ff"),
            ExportCell::Text("naïve \"é\" 日本, \n line"),
        ])
        .unwrap();
    exporter.write_cells(&[ExportCell::Null; 9]).unwrap();
    assert_eq!(exporter.finish().unwrap(), 2);
    let sql_path = path.display().to_string().replace('\'', "''");
    (dir, sql_path)
}

#[test]
fn duckdb_reads_the_types_and_values_of_every_compression() {
    for compression in [ParquetCompression::Snappy, ParquetCompression::None] {
        let (_dir, path) = written(compression);
        let connection = duckdb::Connection::open_in_memory().unwrap();
        connection.execute_batch("SET TimeZone = 'UTC'").unwrap();
        let mut describe = connection.prepare(&format!("DESCRIBE SELECT * FROM read_parquet('{path}')")).unwrap();
        let described: Vec<(String, String)> = describe
            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let described: Vec<(&str, &str)> = described.iter().map(|(name, kind)| (name.as_str(), kind.as_str())).collect();
        assert_eq!(
            described,
            [
                ("b", "BOOLEAN"),
                ("i", "BIGINT"),
                ("f", "DOUBLE"),
                ("d", "DECIMAL(10,2)"),
                ("dt", "DATE"),
                ("ts", "TIMESTAMP"),
                ("tz", "TIMESTAMP WITH TIME ZONE"),
                ("bin", "BLOB"),
                ("s", "VARCHAR"),
            ],
            "{compression:?}"
        );
        let mut select = connection
            .prepare(&format!(
                "SELECT b::VARCHAR, i::VARCHAR, f::VARCHAR, d::VARCHAR, dt::VARCHAR, ts::VARCHAR, epoch_us(tz)::VARCHAR, \
                 hex(bin), s FROM read_parquet('{path}')"
            ))
            .unwrap();
        let rows: Vec<Vec<Option<String>>> = select
            .query_map([], |row| (0..9).map(|index| row.get::<_, Option<String>>(index)).collect())
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let text = |value: &str| Some(value.to_string());
        assert_eq!(
            rows[0],
            [
                text("true"),
                text("-42"),
                text("2.5"),
                text("-1234.50"),
                text("2024-02-29"),
                text("2024-02-29 13:14:15.123456"),
                // 13:14:15 at +02:00 is 11:14:15 UTC; 2024-02-29 is day 19782.
                text(&(19782_i64 * 86_400_000_000 + (11 * 3600 + 14 * 60 + 15) * 1_000_000).to_string()),
                text("00FF"),
                text("naïve \"é\" 日本, \n line"),
            ],
            "{compression:?}"
        );
        assert!(rows[1].iter().all(Option::is_none), "the NULLs are kept: {:?}", rows[1]);
    }
}
