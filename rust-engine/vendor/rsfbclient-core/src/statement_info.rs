use crate::{ibase, Charset, FbError, StmtType};

/// An input parameter reported before client-side type conversion.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParameterDesc {
    /// SQL type code without the nullable bit.
    pub sql_type: u32,
    /// Character set for character fields or subtype for BLOBs.
    pub sub_type: i16,
    /// Scale of a fixed-point number.
    pub scale: i16,
    /// Length of the value in bytes.
    pub length: i16,
    /// Whether the value can be NULL.
    pub nullable: bool,
}

/// Description of a prepared output column, including its origin when known.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ColumnDesc {
    /// Result-set name or alias.
    pub name: String,
    /// Underlying field, when this column refers to a field.
    pub field: Option<String>,
    /// Relation, view or procedure which supplies the field.
    pub relation: Option<String>,
    /// Context alias of the relation, when available.
    pub relation_alias: Option<String>,
    /// Owner of the relation, when available.
    pub owner: Option<String>,
    /// SQL type code without the nullable bit.
    pub sql_type: u32,
    /// Character set for character fields or subtype for BLOBs.
    pub sub_type: i16,
    /// Scale of a fixed-point number.
    pub scale: i16,
    /// Length of the value in bytes.
    pub length: i16,
    /// Whether the value can be NULL.
    pub nullable: bool,
}

/// Metadata for a prepared statement. No cursor needs to be opened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatementDescription {
    pub statement_type: StmtType,
    /// Input parameters in binding order, including repeated named markers.
    pub parameters: Vec<ParameterDesc>,
    /// Result columns in projection order.
    pub columns: Vec<ColumnDesc>,
}

impl From<ColumnDesc> for ParameterDesc {
    fn from(value: ColumnDesc) -> Self {
        Self {
            sql_type: value.sql_type,
            sub_type: value.sub_type,
            scale: value.scale,
            length: value.length,
            nullable: value.nullable,
        }
    }
}

/// Read the statement's input and output descriptors using SQL-info.
///
/// Kept here so the native and wire adapters share the same paging and decoder.
#[doc(hidden)]
pub fn read_statement_descriptors(
    charset: &Charset,
    mut info: impl FnMut(&[u8]) -> Result<Vec<u8>, FbError>,
) -> Result<(Vec<ParameterDesc>, Vec<ColumnDesc>), FbError> {
    let inputs = read_descriptors(ibase::isc_info_sql_bind, charset, &mut info)?;
    let outputs = read_descriptors(ibase::isc_info_sql_select, charset, &mut info)?;
    Ok((
        inputs.into_iter().map(ParameterDesc::from).collect(),
        outputs,
    ))
}

fn read_descriptors(
    kind: u32,
    charset: &Charset,
    info: &mut impl FnMut(&[u8]) -> Result<Vec<u8>, FbError>,
) -> Result<Vec<ColumnDesc>, FbError> {
    let type_items = [
        ibase::isc_info_sql_sqlda_seq as u8,
        ibase::isc_info_sql_type as u8,
        ibase::isc_info_sql_sub_type as u8,
        ibase::isc_info_sql_scale as u8,
        ibase::isc_info_sql_length as u8,
        ibase::isc_info_sql_null_ind as u8,
    ];
    let column_items = [
        ibase::isc_info_sql_field as u8,
        ibase::isc_info_sql_relation as u8,
        ibase::isc_info_sql_owner as u8,
        ibase::isc_info_sql_alias as u8,
    ];
    let mut descriptors = Vec::new();
    let mut expected_count = None;

    loop {
        let before = descriptors.len();
        let start = u16::try_from(before + 1).map_err(|_| invalid_info())?;
        let [low, high] = start.to_le_bytes();
        let mut request = vec![
            ibase::isc_info_sql_sqlda_start as u8,
            2,
            low,
            high,
            kind as u8,
            ibase::isc_info_sql_describe_vars as u8,
        ];
        request.extend_from_slice(&type_items);
        if kind == ibase::isc_info_sql_select {
            request.extend_from_slice(&column_items);
        }
        request.push(ibase::isc_info_sql_describe_end as u8);

        let buffer = info(&request)?;
        let data = buffer
            .strip_prefix(&[kind as u8, ibase::isc_info_sql_describe_vars as u8])
            .ok_or_else(invalid_info)?;
        let (count_bytes, data) = take_item(data)?;
        let count = usize::try_from(integer(count_bytes)?).map_err(|_| invalid_info())?;
        if *expected_count.get_or_insert(count) != count || count > u16::MAX as usize {
            return Err(invalid_info());
        }
        let truncated = parse_page(data, charset, &mut descriptors)?;
        if descriptors.len() == count {
            return Ok(descriptors);
        }
        if !truncated || descriptors.len() <= before || descriptors.len() > count {
            return Err(invalid_info());
        }
    }
}

fn parse_page(
    mut data: &[u8],
    charset: &Charset,
    out: &mut Vec<ColumnDesc>,
) -> Result<bool, FbError> {
    let mut current: Option<ColumnDesc> = None;
    while let Some((&kind, rest)) = data.split_first() {
        data = rest;
        match u32::from(kind) {
            ibase::isc_info_end if current.is_none() => return Ok(false),
            ibase::isc_info_truncated => return Ok(true),
            ibase::isc_info_sql_describe_end => {
                let mut column = current.take().ok_or_else(invalid_info)?;
                if column.sql_type == 0 {
                    return Err(invalid_info());
                }
                if column.relation.is_none() {
                    column.field = None;
                }
                out.push(column);
            }
            ibase::isc_info_sql_sqlda_seq => {
                let (value, rest) = take_item(data)?;
                data = rest;
                if current.is_some() || integer(value)? as usize != out.len() + 1 {
                    return Err(invalid_info());
                }
                current = Some(ColumnDesc::default());
            }
            kind => {
                let (value, rest) = take_item(data)?;
                data = rest;
                let desc = current.as_mut().ok_or_else(invalid_info)?;
                match kind {
                    ibase::isc_info_sql_type => {
                        let sql_type = integer(value)? as u32;
                        desc.sql_type = sql_type & !1;
                        desc.nullable |= sql_type & 1 != 0;
                    }
                    ibase::isc_info_sql_sub_type => desc.sub_type = integer(value)? as i16,
                    ibase::isc_info_sql_scale => desc.scale = integer(value)? as i16,
                    ibase::isc_info_sql_length => desc.length = integer(value)? as i16,
                    ibase::isc_info_sql_null_ind => desc.nullable |= integer(value)? != 0,
                    ibase::isc_info_sql_alias => desc.name = charset.decode_lossy(value),
                    ibase::isc_info_sql_field if !value.is_empty() => {
                        desc.field = Some(charset.decode_lossy(value));
                    }
                    ibase::isc_info_sql_relation if !value.is_empty() => {
                        desc.relation = Some(charset.decode_lossy(value));
                    }
                    ibase::isc_info_sql_owner if !value.is_empty() => {
                        desc.owner = Some(charset.decode_lossy(value));
                    }
                    _ => {}
                }
            }
        }
    }
    Err(invalid_info())
}

fn take_item(data: &[u8]) -> Result<(&[u8], &[u8]), FbError> {
    if let [low, high, payload @ ..] = data {
        let len = u16::from_le_bytes([*low, *high]) as usize;
        return payload.split_at_checked(len).ok_or_else(invalid_info);
    }
    Err(invalid_info())
}

fn integer(value: &[u8]) -> Result<i32, FbError> {
    if value.is_empty() || value.len() > 4 {
        return Err(invalid_info());
    }
    let fill = if value[value.len() - 1] & 0x80 != 0 {
        0xff
    } else {
        0
    };
    let mut bytes = [fill; 4];
    bytes[..value.len()].copy_from_slice(value);
    Ok(i32::from_le_bytes(bytes))
}

fn invalid_info() -> FbError {
    "Invalid prepared statement metadata".into()
}

/// The plan of a prepared statement. A plan is text the server makes while it prepares.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StatementPlan {
    /// The legacy plan, `PLAN (T NATURAL)`. Empty for a statement that has none (`INSERT ... VALUES`).
    pub legacy: Option<String>,
    /// The explained plan (Firebird 3 and later): one line per step of the access path, with its
    /// cursors and cardinalities. `None` when the server does not give it.
    pub explained: Option<String>,
    /// A plan did not fit in the reply (a reply holds at most 64 KB, and an item of it 64 KB less
    /// a few bytes) and was cut off: `legacy` or `explained` is `None` for it, which is not "no
    /// plan".
    pub truncated: bool,
}

/// Reads the plan of a prepared statement through `info`, the statement's `isc_dsql_sql_info`.
/// The explained plan is asked for apart from the legacy one: a server that does not know the
/// item (before Firebird 3) must not cost the legacy plan.
pub fn read_statement_plan(
    charset: &Charset,
    mut info: impl FnMut(&[u8]) -> Result<Vec<u8>, FbError>,
) -> Result<StatementPlan, FbError> {
    let mut truncated = false;
    let mut one = |item: u32| -> Result<Option<String>, FbError> {
        let item = item as u8;
        let reply = info(&[item])?;
        let mut data = reply.as_slice();
        while let Some((&kind, rest)) = data.split_first() {
            data = rest;
            if kind == ibase::isc_info_end as u8 {
                break;
            }
            if kind == ibase::isc_info_truncated as u8 {
                // The item did not fit: it is not in the reply, which is not a statement with no plan.
                truncated = true;
                break;
            }
            let (value, rest) = take_item(data)?;
            data = rest;
            if kind == item {
                let text = charset.decode_lossy(value);
                let text = text.trim();
                return Ok((!text.is_empty()).then(|| text.to_owned()));
            }
        }
        Ok(None)
    };
    let legacy = one(ibase::isc_info_sql_get_plan)?;
    let explained = one(ibase::isc_info_sql_explain_plan).unwrap_or(None);
    Ok(StatementPlan {
        legacy,
        explained,
        truncated,
    })
}

#[cfg(test)]
mod plan_tests {
    use super::*;
    use crate::charset::UTF_8;

    fn reply(item: u32, text: &str) -> Vec<u8> {
        let mut out = vec![item as u8];
        out.extend((text.len() as u16).to_le_bytes());
        out.extend(text.as_bytes());
        out.push(ibase::isc_info_end as u8);
        out
    }

    #[test]
    fn both_plans_are_read_and_a_server_without_the_explained_one_keeps_the_legacy_plan() {
        let plan = read_statement_plan(&UTF_8, |items| {
            Ok(match items[0] as u32 {
                ibase::isc_info_sql_get_plan => reply(ibase::isc_info_sql_get_plan, "\nPLAN (T NATURAL)"),
                _ => reply(ibase::isc_info_sql_explain_plan, "Select Expression\n    -> Table \"T\" Full Scan"),
            })
        })
        .unwrap();
        assert_eq!(plan.legacy.as_deref(), Some("PLAN (T NATURAL)"));
        assert_eq!(plan.explained.as_deref(), Some("Select Expression\n    -> Table \"T\" Full Scan"));

        let old = read_statement_plan(&UTF_8, |items| {
            if items[0] as u32 == ibase::isc_info_sql_get_plan {
                Ok(reply(ibase::isc_info_sql_get_plan, "PLAN (T NATURAL)"))
            } else {
                Err("unknown info item".into())
            }
        })
        .unwrap();
        assert_eq!((old.legacy.as_deref(), old.explained), (Some("PLAN (T NATURAL)"), None));

        let none = read_statement_plan(&UTF_8, |_| Ok(vec![ibase::isc_info_end as u8])).unwrap();
        assert_eq!(none, StatementPlan::default());
    }

    /// A plan that did not fit in the reply is marked, never reported as no plan.
    #[test]
    fn a_plan_that_did_not_fit_is_marked_truncated() {
        let cut = read_statement_plan(&UTF_8, |items| {
            Ok(if items[0] as u32 == ibase::isc_info_sql_get_plan {
                vec![ibase::isc_info_truncated as u8]
            } else {
                reply(ibase::isc_info_sql_explain_plan, "Select Expression")
            })
        })
        .unwrap();
        assert_eq!(cut.legacy, None);
        assert_eq!(cut.explained.as_deref(), Some("Select Expression"));
        assert!(cut.truncated);
        assert!(!read_statement_plan(&UTF_8, |_| Ok(vec![ibase::isc_info_end as u8])).unwrap().truncated);
    }

    /// A column name that is no text in the connection's charset is read as far as it goes.
    #[test]
    fn a_column_name_that_is_no_text_is_read_lossily() {
        let mut data = vec![ibase::isc_info_sql_sqlda_seq as u8, 4, 0, 1, 0, 0, 0];
        data.extend([ibase::isc_info_sql_type as u8, 4, 0, 0xC4, 0x01, 0, 0]);
        data.extend([ibase::isc_info_sql_alias as u8, 3, 0, b'A', 0xFF, b'B']);
        data.push(ibase::isc_info_sql_describe_end as u8);
        data.push(ibase::isc_info_end as u8);
        let mut out = Vec::new();
        parse_page(&data, &UTF_8, &mut out).unwrap();
        assert_eq!(out[0].name, "A\u{FFFD}B");
    }
}
