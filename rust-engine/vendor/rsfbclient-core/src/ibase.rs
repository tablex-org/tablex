//! The numeric constants of the Firebird client API that this client uses, written by hand from the
//! public documentation named at each group (the InterBase 6.0 API Guide, the Firebird Language
//! Reference, the Firebird release notes and the Firebird wire protocol document). Only what the
//! client uses is here.

#![allow(non_upper_case_globals, non_camel_case_types)]

// SQL data type codes (`sqltype` of an XSQLVAR, without the low NULL-indicator bit).
// Source: The InterBase 6.0 API Guide ("SQLDA", data type constants) and the Firebird Language Reference (data types);
// the wire protocol document ("Firebird Wire Protocol", `blr` and `sqlda` description) for the Firebird 3 and 4 additions.

pub const SQL_ARRAY: u32 = 540;
pub const SQL_BLOB: u32 = 520;
pub const SQL_BOOLEAN: u32 = 32764;
pub const SQL_DEC16: u32 = 32760;
pub const SQL_DEC34: u32 = 32762;
pub const SQL_DOUBLE: u32 = 480;
pub const SQL_D_FLOAT: u32 = 530;
pub const SQL_FLOAT: u32 = 482;
pub const SQL_INT128: u32 = 32752;
pub const SQL_INT64: u32 = 580;
pub const SQL_LONG: u32 = 496;
pub const SQL_NULL: u32 = 32766;
pub const SQL_SHORT: u32 = 500;
pub const SQL_TEXT: u32 = 452;
pub const SQL_TIMESTAMP: u32 = 510;
pub const SQL_TIMESTAMP_TZ: u32 = 32754;
pub const SQL_TIME_TZ: u32 = 32756;
pub const SQL_TYPE_DATE: u32 = 570;
pub const SQL_TYPE_TIME: u32 = 560;
pub const SQL_VARYING: u32 = 448;

// `isc_dsql_free_statement` options.
// Source: InterBase 6.0 API Guide (`isc_dsql_free_statement`).

pub const DSQL_close: u16 = 1;
pub const DSQL_drop: u16 = 2;

// `isc_dsql_sql_info` items, and the words that end or cut the reply.
// Source: InterBase 6.0 API Guide ("Working with dynamic SQL", `isc_dsql_sql_info`); `isc_info_sql_explain_plan` is the Firebird 3 addition of the Firebird 3.0 release notes.

pub const isc_info_end: u32 = 1;
pub const isc_info_sql_alias: u32 = 19;
pub const isc_info_sql_bind: u32 = 5;
pub const isc_info_sql_describe_end: u32 = 8;
pub const isc_info_sql_describe_vars: u32 = 7;
pub const isc_info_sql_explain_plan: u32 = 26;
pub const isc_info_sql_field: u32 = 16;
pub const isc_info_sql_get_plan: u32 = 22;
pub const isc_info_sql_length: u32 = 14;
pub const isc_info_sql_null_ind: u32 = 15;
pub const isc_info_sql_owner: u32 = 18;
pub const isc_info_sql_records: u32 = 23;
pub const isc_info_sql_relation: u32 = 17;
pub const isc_info_sql_scale: u32 = 13;
pub const isc_info_sql_select: u32 = 4;
pub const isc_info_sql_sqlda_seq: u32 = 9;
pub const isc_info_sql_sqlda_start: u32 = 20;
pub const isc_info_sql_stmt_type: u32 = 21;
pub const isc_info_sql_sub_type: u32 = 12;
pub const isc_info_sql_type: u32 = 11;
pub const isc_info_truncated: u32 = 2;

// `isc_blob_info` and `isc_request_info` items.
// Source: InterBase 6.0 API Guide (`isc_blob_info`, `isc_request_info`).

pub const isc_info_blob_max_segment: u32 = 5;
pub const isc_info_blob_num_segments: u32 = 4;
pub const isc_info_blob_total_length: u32 = 6;
pub const isc_info_blob_type: u32 = 7;
pub const isc_info_req_delete_count: u32 = 16;
pub const isc_info_req_insert_count: u32 = 14;
pub const isc_info_req_select_count: u32 = 13;
pub const isc_info_req_update_count: u32 = 15;

// `isc_database_info` items.
// Source: InterBase 6.0 API Guide (`isc_database_info`).

pub const db_info_types_isc_info_reads: u32 = 5;

// Transaction parameter buffer (TPB) items.
// Source: InterBase 6.0 API Guide ("Transaction parameter buffer"); `isc_tpb_lock_timeout` is the Firebird 2.0 release notes.

pub const isc_tpb_concurrency: i8 = 2;
pub const isc_tpb_consistency: i8 = 1;
pub const isc_tpb_lock_timeout: i8 = 21;
pub const isc_tpb_no_rec_version: i8 = 18;
pub const isc_tpb_nowait: i8 = 7;
pub const isc_tpb_read: i8 = 8;
pub const isc_tpb_read_committed: i8 = 15;
pub const isc_tpb_rec_version: i8 = 17;
pub const isc_tpb_version3: i8 = 3;
pub const isc_tpb_wait: i8 = 6;
pub const isc_tpb_write: i8 = 9;

// Database parameter buffer (DPB) items.
// Source: InterBase 6.0 API Guide ("Database parameter buffer"); the authentication items (`isc_dpb_auth_plugin_*`, `isc_dpb_specific_auth_data`) are in the Firebird wire protocol document and the Firebird 3.0 release notes.

pub const isc_dpb_auth_plugin_list: u32 = 85;
pub const isc_dpb_auth_plugin_name: u32 = 86;
pub const isc_dpb_lc_ctype: u32 = 48;
pub const isc_dpb_no_db_triggers: u32 = 72;
pub const isc_dpb_page_size: u32 = 4;
pub const isc_dpb_specific_auth_data: u32 = 84;
pub const isc_dpb_sql_dialect: u32 = 63;
pub const isc_dpb_sql_role_name: u32 = 60;
pub const isc_dpb_user_name: u16 = 28;
pub const isc_dpb_version1: u32 = 1;
pub const isc_dpb_version2: u32 = 2;

// Array slice description language (SDL).
// Source: InterBase 6.0 API Guide ("Array slice description language").

pub const isc_sdl_do2: u32 = 34;
pub const isc_sdl_element: u32 = 36;
pub const isc_sdl_eoc: u32 = 255;
pub const isc_sdl_field: u32 = 4;
pub const isc_sdl_long_integer: u32 = 11;
pub const isc_sdl_relation: u32 = 2;
pub const isc_sdl_scalar: u32 = 8;
pub const isc_sdl_struct: u32 = 6;
pub const isc_sdl_variable: u32 = 7;
pub const isc_sdl_version1: u32 = 1;

// Status vector argument types.
// Source: InterBase 6.0 API Guide ("Handling error conditions", the status vector).

pub const isc_arg_end: u32 = 0;
pub const isc_arg_gds: u32 = 1;
pub const isc_arg_interpreted: u32 = 5;
pub const isc_arg_number: u32 = 4;
pub const isc_arg_sql_state: u32 = 19;
pub const isc_arg_string: u32 = 2;
pub const isc_arg_warning: u32 = 18;

// `fb_cancel_operation` kinds.
// Source: The Firebird 2.5 release notes (`fb_cancel_operation`); the wire protocol document (`op_cancel`).

pub const fb_cancel_abort: u32 = 4;
pub const fb_cancel_raise: u32 = 3;

// Error codes (`gds` codes of the status vector).
// Source: The "Firebird Error Codes and Messages" appendix of the Firebird Language Reference.

pub const isc_att_shutdown: u32 = 335544856;
pub const isc_cancelled: u32 = 335544794;
pub const isc_conn_lost: u32 = 335544648;
pub const isc_eds_connection: u32 = 335544921;
pub const isc_eds_statement: u32 = 335544926;
pub const isc_except: u32 = 335544517;
pub const isc_lost_db_connection: u32 = 335544741;
pub const isc_net_read_err: u32 = 335544726;
pub const isc_net_write_err: u32 = 335544727;
pub const isc_network_error: u32 = 335544721;
pub const isc_no_priv: u32 = 335544352;
pub const isc_random: u32 = 335544382;
pub const isc_read_only_trans: u32 = 335544361;
pub const isc_shutdown: u32 = 335544528;
pub const isc_shutdown_timeout: u32 = 335544917;
pub const isc_sqlerr: u32 = 335544436;
pub const isc_stack_trace: u32 = 335544842;
pub const isc_string_truncation: u32 = 335544914;

// Date and time.
// Source: The InterBase 6.0 API Guide ("ISC_DATE, ISC_TIME"): a date is the number of days since 17 November 1858, a time
// is in units of 1/10000 of a second since midnight.

pub const ISC_TIME_SECONDS_PRECISION: u32 = 10000;

/// A date: days since 17 November 1858 (the Modified Julian Day epoch).
pub type ISC_DATE = i32;
/// A time of day: units of 1/10000 of a second since midnight.
pub type ISC_TIME = u32;

/// A timestamp: a date and a time of day.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ISC_TIMESTAMP {
    pub timestamp_date: ISC_DATE,
    pub timestamp_time: ISC_TIME,
}
