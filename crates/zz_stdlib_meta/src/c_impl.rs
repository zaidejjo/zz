//! Embedded-C native resolution: ZZ spelling -> C runtime symbol.
//!
//! Single source of truth (relocated from `zz_codegen_ffi::natives`).
//! The AOT crate re-exports it through a generated shim so callers and
//! the drift gate keep one table instead of two.

pub fn native_impl(name: &str) -> Option<&'static str> {
    match name {
        // Internal IO primitives (pure-ZZ `std.io` builds on these).
        "__zz_io_stdout_write" => Some("zz_io_stdout_write"),
        "__zz_io_stdout_flush" => Some("zz_io_stdout_flush"),
        "__zz_io_stdin_read_line" => Some("zz_io_stdin_read_line"),
        "__zz_io_format" => Some("zz_io_format"),
        "__zz_io_print_args" => Some("zz_io_print_args"),
        "__zz_io_print_one" => Some("zz_io_print_one"),
        "__zz_io_println_one" => Some("zz_io_println_one"),
        // Builtin assertions — always available, no import required.
        // `fail` stays a Rust VM native with a C twin (called from pure-ZZ
        // `assert`, so it must remain resolvable in both engines).
        "fail" => Some("zz_fail"),
        // Raw error primitive for pure-ZZ assert bodies (no `fail: ` prefix).
        "__zz_fail_raw" => Some("zz_fail_raw"),
        // `assert_eq`/`assert_gt`/`assert_lt` stay Rust VM natives (structural
        // diffing, mixed numeric comparison) but each has a C twin in core.c,
        // so AOT resolves them (CRuntime tier, same as `assert_snapshot`).
        // `assert_ne`/`assert_approx_eq`/`assert_contains`/`assert_starts_with`/
        // `assert_ends_with`/`assert_len`/`assert_is_*` are pure-ZZ — no C twin.
        "tmp_dir" => Some("zz_test_temp_dir"),
        "free_port" => Some("zz_test_free_port"),
        "assert_snapshot" => Some("zz_assert_snapshot"),
        "assert_eq" => Some("zz_assert_eq"),
        "assert_gt" => Some("zz_assert_gt"),
        "assert_lt" => Some("zz_assert_lt"),
        "std.test.assert_snapshot" => Some("zz_assert_snapshot"),
        "std.test.assert_eq" => Some("zz_assert_eq"),
        "std.test.assert_gt" => Some("zz_assert_gt"),
        "std.test.assert_lt" => Some("zz_assert_lt"),
        "black_box" => Some("zz_black_box"),
        // `std.test.*` aliases for the test helpers above.
        "std.test.tmp_dir" => Some("zz_test_temp_dir"),
        "std.test.free_port" => Some("zz_test_free_port"),
        "std.test.black_box" => Some("zz_black_box"),
        // Debug print preserving Option wrappers; returns its argument.
        "dbg" => Some("zz_dbg"),
        "len" => Some("zz_len"),
        "std.str.ord" => Some("zz_ord"),
        "std.str.chr" => Some("zz_chr"),
        "std.vec.map" => Some("zz_iter_map"),
        "std.vec.filter" => Some("zz_iter_filter"),
        "std.vec.enumerate" => Some("zz_iter_enumerate"),
        "std.vec.zip" => Some("zz_iter_zip"),
        "clone" => Some("zz_clone_deep"),
        "range" => Some("zz_range3"),
        "typeof" => Some("zz_typeof"),
        "int" => Some("zz_int_cast"),
        "float" => Some("zz_float_cast"),
        "bool" => Some("zz_bool_cast"),
        "str" => Some("zz_str_cast"),
        // vec methods — canonical `std.vec.*` spellings only.
        "std.vec.len" => Some("zz_vec_len"),
        // NOTE: `std.bytes.len` removed — builtin `len(b)` covers bytes.
        "std.vec.push" => Some("zz_vec_push"),
        "std.vec.pop" => Some("zz_vec_pop"),
        "std.vec.remove" => Some("zz_vec_remove"),
        "std.vec.insert" => Some("zz_vec_insert"),
        "std.vec.join" => Some("zz_str_join"),
        "std.vec.contains" => Some("zz_vec_contains"),
        "std.vec.sort" => Some("zz_vec_sort"),
        "std.vec.sort_by" => Some("zz_vec_sort_by"),
        "std.vec.sort_by_desc" => Some("zz_vec_sort_by_desc"),
        "std.vec.sort_key" => Some("zz_vec_sort_key"),
        "std.vec.reverse" => Some("zz_vec_reverse"),
        // str — canonical `std.str.*` spellings only.
        "std.str.length" => Some("zz_str_length"),
        "std.str.to_lower" => Some("zz_str_lower"),
        "std.str.to_upper" => Some("zz_str_upper"),
        "std.str.replace" => Some("zz_str_replace"),
        "std.str.count" => Some("zz_str_count"),
        "std.str.contains" => Some("zz_str_contains"),
        "std.str.starts_with" => Some("zz_str_startswith"),
        "std.str.ends_with" => Some("zz_str_endswith"),
        "std.str.trim" => Some("zz_str_trim"),
        "std.str.trim_start" => Some("zz_str_trim_start"),
        "std.str.trim_end" => Some("zz_str_trim_end"),
        "std.str.join" => Some("zz_str_join"),
        "std.str.split" => Some("zz_str_split"),
        "std.str.find" => Some("zz_str_find"),
        "std.str.rfind" => Some("zz_str_rfind"),
        "std.str.starts_with_at" => Some("zz_str_starts_with_at"),
        "std.str.ends_with_at" => Some("zz_str_ends_with_at"),
        "std.str.trim_span" => Some("zz_str_trim_span"),
        "std.str.find_in" => Some("zz_str_find_in"),
        "std.str.rfind_in" => Some("zz_str_rfind_in"),
        "std.str.count_in" => Some("zz_str_count_in"),
        "std.str.classify" => Some("zz_str_classify"),
        "std.str.bytes" => Some("zz_str_bytes"),
        "std.str.byte_len" => Some("zz_str_byte_len"),
        "std.bytes.to_str" => Some("zz_bytes_to_str"),
        "std.bytes.to_ints" => Some("zz_bytes_to_ints"),
        "std.cell.new" => Some("zz_cell_new"),
        "std.cell.get" => Some("zz_cell_get"),
        "std.cell.set" => Some("zz_cell_set"),
        "std.cell.drop" => Some("zz_cell_drop"),
        "std.bytes.finish" => Some("zz_bytes_finish"),
        // math
        // PNSA: math.abs/signum/is_even/is_odd/min/max/clamp moved to pure-Zz (scalar.zz).
        // PNSA: math.sum/product/count/gcd/lcm/factorial/isqrt moved to pure-Zz (int.zz).
        // PNSA: math.min_arr/max_arr/mean/median/mean_f/median_f/sum_f/product_f moved to pure-Zz (stats.zz).
        // PNSA: math.dot_product/magnitude/matrix_mul moved to pure-Zz (linalg.zz).
        // PNSA: math.floor/ceil/trunc/round moved to pure-Zz (rounding.zz).
        // PNSA: math.sqrt/log/log10/exp/pow/hypot/root/is_nan/is_inf/random/rand_range moved to pure-Zz (log.zz).
        // PNSA: math.sin/cos/tan/asin/acos/atan/sin_deg/cos_deg/tan_deg/to_radians/to_degrees moved to pure-Zz (trig.zz).
        // All pure-ZZ bodies are lowered to C directly by the AOT codegen.
        // The transcendentals below additionally get libm C twins (math.c) for the AOT fast-path;
        // VM-side Rust natives call the same system libm, keeping VM and AOT bit-identical.
        "math.sin" | "std.math.sin" => Some("zz_math_sin"),
        "math.cos" | "std.math.cos" => Some("zz_math_cos"),
        "math.tan" | "std.math.tan" => Some("zz_math_tan"),
        "math.asin" | "std.math.asin" => Some("zz_math_asin"),
        "math.acos" | "std.math.acos" => Some("zz_math_acos"),
        "math.atan" | "std.math.atan" => Some("zz_math_atan"),
        "math.log" | "std.math.log" => Some("zz_math_log"),
        "math.log10" | "std.math.log10" => Some("zz_math_log10"),
        "math.exp" | "std.math.exp" => Some("zz_math_exp"),
        "math.sqrt" | "std.math.sqrt" => Some("zz_math_sqrt"),
        // math.pow is wired to the zz_math_pow libm twin (math.c) for the
        // AOT fast-path; VM calls the same libm, keeping VM and native
        // bit-identical (~1 ulp acceptance, no concrete repro).
        "math.pow" | "std.math.pow" => Some("zz_math_pow"),
        // math.abs is generic <T: Num + Ord> — returns int for int input,
        "math.floor" | "std.math.floor" => Some("zz_math_floor"),
        "math.ceil" | "std.math.ceil" => Some("zz_math_ceil"),
        "math.clamp" | "std.math.clamp" => Some("zz_math_clamp"),
        "math.PI" | "std.math.PI" => Some("zz_math_pi"),
        "math.E" | "std.math.E" => Some("zz_math_e"),
        "math.TAU" | "std.math.TAU" => Some("zz_math_tau"),
        "math.INF" | "std.math.INF" => Some("zz_math_inf"),
        "math.NAN" | "std.math.NAN" => Some("zz_math_nan"),
        // json
        "std.json.parse" => Some("zz_json_parse"),
        "std.json.stringify" => Some("zz_json_stringify"),
        "std.json.null" => Some("zz_json_null"),
        "std.json.get" => Some("zz_json_get"),
        "std.json.as_str" => Some("zz_json_as_str"),
        "std.json.as_int" => Some("zz_json_as_int"),
        "std.json.as_float" => Some("zz_json_as_float"),
        "std.json.as_bool" => Some("zz_json_as_bool"),
        "std.json.type" => Some("zz_json_type"),
        "std.json.len" => Some("zz_json_len"),
        "std.json.keys" => Some("zz_json_keys"),
        "std.json.has" => Some("zz_json_has"),
        "std.json.pretty" => Some("zz_json_pretty"),
        "std.json.merge" => Some("zz_json_merge"),
        "std.json.deep_get" => Some("zz_json_deep_get"),
        "std.json.array_push" => Some("zz_json_array_push"),
        // env
        "std.env.get" => Some("zz_env_get"),
        "std.env.var" => Some("zz_env_var"),
        "std.env.set" => Some("zz_env_set"),
        "std.env.remove" => Some("zz_env_remove"),
        "std.env.vars" => Some("zz_env_vars"),
        "std.env.cwd" => Some("zz_env_cwd"),
        "std.env.set_cwd" => Some("zz_env_set_cwd"),
        "std.env.exe_path" => Some("zz_env_exe_path"),
        "std.env.home_dir" => Some("zz_env_home_dir"),
        "std.env.tmp_dir" => Some("zz_env_temp_dir"),
        "std.env.user" => Some("zz_env_user"),
        "std.env.os" => Some("zz_env_os"),
        "std.env.arch" => Some("zz_env_arch"),
        "std.env.args" => Some("zz_env_args"),
        // dict
        "dict.len" => Some("zz_dict_len_val"),
        "dict.keys" => Some("zz_dict_keys"),
        "dict.has" => Some("zz_dict_has"),
        // option / result — canonical `std.*` spellings only.
        "std.option.expect" => Some("zz_option_expect"),
        "std.result.expect" => Some("zz_result_expect"),
        "std.option.unwrap" => Some("zz_option_unwrap"),
        "std.option.unwrap_or" => Some("zz_option_unwrap_or"),
        "std.result.unwrap" => Some("zz_result_unwrap"),
        "std.result.unwrap_or" => Some("zz_result_unwrap_or"),
        // Bare method spellings resolve to the same symbols as their
        // `std.*` twins (mirrors the ffi_impl convention).
        "option.expect" => Some("zz_option_expect"),
        "option.unwrap" => Some("zz_option_unwrap"),
        "option.unwrap_or" => Some("zz_option_unwrap_or"),
        "result.expect" => Some("zz_result_expect"),
        "result.unwrap" => Some("zz_result_unwrap"),
        "result.unwrap_or" => Some("zz_result_unwrap_or"),
        // fs — comprehensive non-blocking filesystem (C runtime in
        // core.c; unified `fs:<op>:<code>` diagnostics match the VM).
        // fs — canonical `std.fs.*` spellings only.
        "std.fs.read" => Some("zz_fs_read"),
        "std.fs.read_bytes" => Some("zz_fs_read_bytes"),
        "std.fs.write" => Some("zz_fs_write"),
        "std.fs.append" => Some("zz_fs_append"),
        "std.fs.copy" => Some("zz_fs_copy"),
        "std.fs.move" => Some("zz_fs_move"),
        "std.fs.exists" => Some("zz_fs_exists"),
        "std.fs.is_file" => Some("zz_fs_is_file"),
        "std.fs.is_dir" => Some("zz_fs_is_dir"),
        "std.fs.remove" => Some("zz_fs_remove"),
        "std.fs.mkdir" => Some("zz_fs_mkdir"),
        "std.fs.mkdir_all" => Some("zz_fs_mkdir_all"),
        "std.fs.readdir" => Some("zz_fs_readdir"),
        "std.fs.read_dir" => Some("zz_fs_read_dir"),
        "std.fs.remove_dir_all" => Some("zz_fs_remove_dir_all"),
        "std.fs.walk_dir" => Some("zz_fs_walk_dir"),
        "std.fs.stat" => Some("zz_fs_stat"),
        "std.fs.scan_counts" => Some("zz_fs_scan_counts"),
        "std.fs.is_generated" => Some("zz_fs_is_generated"),
        "std.fs.open" => Some("zz_fs_open"),
        "std.fs.read_chunk" => Some("zz_fs_read_chunk"),
        "std.fs.read_chunk_bytes" => Some("zz_fs_read_chunk_bytes"),
        "std.fs.write_chunk" => Some("zz_fs_write_chunk"),
        "std.fs.seek" => Some("zz_fs_seek"),
        "std.fs.flush" => Some("zz_fs_flush"),
        "std.fs.close" => Some("zz_fs_close"),
        "std.fs.normalize" => Some("zz_fs_normalize"),
        "std.fs.join" => Some("zz_fs_join"),
        "std.fs.basename" => Some("zz_fs_basename"),
        "std.fs.dirname" => Some("zz_fs_dirname"),
        "std.fs.is_absolute" => Some("zz_fs_is_absolute"),
        "std.fs.extension" => Some("zz_fs_extension"),
        "std.fs.osfs" => Some("zz_fs_osfs"),
        "std.fs.memfs" => Some("zz_fs_memfs"),
        "std.fs.tarfs" => Some("zz_fs_tarfs"),
        "std.fs.embedfs" => Some("zz_fs_embedfs"),
        "std.fs.read_to_string_at" => Some("zz_fs_read_to_string_at"),
        "std.fs.read_bytes_at" => Some("zz_fs_read_bytes_at"),
        "std.fs.write_at" => Some("zz_fs_write_at"),
        "std.fs.append_at" => Some("zz_fs_append_at"),
        "std.fs.exists_at" => Some("zz_fs_exists_at"),
        "std.fs.is_file_at" => Some("zz_fs_is_file_at"),
        "std.fs.is_dir_at" => Some("zz_fs_is_dir_at"),
        "std.fs.read_dir_at" => Some("zz_fs_read_dir_at"),
        "std.fs.mkdir_all_at" => Some("zz_fs_mkdir_all_at"),
        "std.fs.remove_file_at" => Some("zz_fs_remove_file_at"),
        // encoding
        "std.encoding.url_encode" => Some("zz_encoding_url_encode"),
        "std.encoding.url_decode" => Some("zz_encoding_url_decode"),
        "std.encoding.base64_encode" => Some("zz_encoding_base64_encode"),
        "std.encoding.base64_decode" => Some("zz_encoding_base64_decode"),
        "std.encoding.hex_encode" => Some("zz_encoding_hex_encode"),
        "std.encoding.hex_decode" => Some("zz_encoding_hex_decode"),
        // time
        "std.time.now_ms" => Some("zz_time_now_ms"),
        "std.time.sleep_ms" => Some("zz_time_sleep_ms"),
        // net tcp
        // net tcp — canonical spellings only.
        "std.net.tcp_connect" => Some("zz_tcp_connect"),
        "std.net.tcp_listen" => Some("zz_tcp_listen"),
        "std.net.accept" => Some("zz_tcp_accept"),
        "std.net.write" => Some("zz_tcp_write"),
        "std.net.read" => Some("zz_tcp_read"),
        "std.net.readline" => Some("zz_tcp_readline"),
        "std.net.read_bytes" => Some("zz_tcp_read_bytes"),
        "std.net.read_exact" => Some("zz_tcp_read_exact"),
        "std.net.write_bytes" => Some("zz_tcp_write_bytes"),
        "std.net.close" => Some("zz_tcp_shutdown"),
        // `tcp_*` qualified spellings for the same `zz_tcp_*` symbols.
        "std.net.tcp_write" => Some("zz_tcp_write"),
        "std.net.tcp_read" => Some("zz_tcp_read"),
        "std.net.tcp_read_bytes" => Some("zz_tcp_read_bytes"),
        "std.net.tcp_read_exact" => Some("zz_tcp_read_exact"),
        "std.net.tcp_write_bytes" => Some("zz_tcp_write_bytes"),
        // Ergonomic / `tcp_*` canonical spellings for the same C symbols.
        "std.net.tcp_accept" => Some("zz_tcp_accept"),
        "std.net.tcp_readline" => Some("zz_tcp_readline"),
        "std.net.read_line" => Some("zz_tcp_readline"),
        "std.net.tcp_shutdown" => Some("zz_tcp_shutdown"),
        "std.net.shutdown" => Some("zz_tcp_shutdown"),
        // net tls — canonical `std.net.tls.*` spellings only.
        // net connection methods.
        "std.net.peer_addr" => Some("zz_tcp_peer_addr"),
        "std.net.local_addr" => Some("zz_tcp_local_addr"),
        "std.net.set_read_timeout" => Some("zz_tcp_set_read_timeout"),
        "std.net.set_write_timeout" => Some("zz_tcp_set_write_timeout"),
        // sqlz (AOT: sqlite3 prepared-statement C impl + postgres via
        // the staticlib; the C handle records the backend).
        // Canonical `sqlz.*` / `std.sqlz.*` (`db` was removed);
        // `pg.*` / `std.sqlz.postgres.*` are the explicit PG spellings
        // (`pg` only exists as an import alias of the nested module).
        // sqlz — canonical `std.sqlz.*` spellings only. `pg.*` aliases
        // removed; `pg` is only an import alias of `std.sqlz.postgres`.
        "std.sqlz.open" => Some("zz_db_open"),
        "std.sqlz.postgres.connect" => Some("zz_pg_connect"),
        "std.sqlz.exec" => Some("zz_db_exec"),
        "std.sqlz.query" => Some("zz_db_query"),
        "std.sqlz.close" => Some("zz_db_close"),
        // `std.sqlz.postgres.*` aliases resolve to the same `zz_db_*`
        // handle symbols (backend is chosen at runtime by the handle).
        "std.sqlz.postgres.close" => Some("zz_db_close"),
        "std.sqlz.postgres.exec" => Some("zz_db_exec"),
        "std.sqlz.postgres.query" => Some("zz_db_query"),
        // MySQL client
        "std.sqlz.mysql.connect" => Some("zz_mysql_connect"),
        "std.sqlz.mysql.exec" => Some("zz_mysql_exec"),
        "std.sqlz.mysql.query" => Some("zz_mysql_query"),
        "std.sqlz.mysql.close" => Some("zz_mysql_close"),
        // channels
        // channels — canonical `std.chan.*` spellings only.
        "std.chan" => Some("zz_chan_new"),
        "std.chan.send" => Some("zz_chan_send"),
        "std.chan.send_batch" => Some("zz_chan_send_batch"),
        "std.chan.recv" => Some("zz_chan_recv"),
        "std.chan.recv_batch" => Some("zz_chan_recv_batch"),
        "std.chan.try_recv" => Some("zz_chan_try_recv"),
        "std.chan.close" => Some("zz_chan_close"),
        "std.chan.try_send" => Some("zz_chan_try_send"),
        // spawn / task join
        // spawn / task join — canonical spellings only.
        "spawn" => Some("zz_spawn"),
        "task.join" => Some("zz_task_join_recv"),
        "task.try_join" => Some("zz_task_try_join"),
        // Qualified `std.task.*` spellings resolve to the same symbols.
        "std.task.join" => Some("zz_task_join_recv"),
        "std.task.spawn" => Some("zz_spawn"),
        "std.task.try_join" => Some("zz_task_try_join"),
        // http (AOT: route table with closure handlers; http.test
        // dispatches in-process; epoll workers serve static OK until Step 2)
        // http — canonical `std.http.*` spellings only.
        "std.http.server" => Some("zz_http_server"),
        "std.http.route_get" => Some("zz_http_route_get"),
        "std.http.route_post" => Some("zz_http_route_post"),
        "std.http.route_put" => Some("zz_http_route_put"),
        "std.http.route_delete" => Some("zz_http_route_delete"),
        "std.http.route" => Some("zz_http_route"),
        "std.http.log" => Some("zz_http_log"),
        "std.http.pipe" => Some("zz_http_pipe"),
        "std.http.pipe_post" => Some("zz_http_pipe_post"),
        "std.http.with_headers" => Some("zz_http_with_headers"),
        "std.http.rate_limit" => Some("zz_http_rate_limit"),
        "std.http.listen" => Some("zz_http_listen"),
        "std.http.listen_cfg" => Some("zz_http_listen_cfg"),
        "std.http.listen_tls" => Some("zz_http_listen_tls"),
        "std.http.listen_tls_cfg" => Some("zz_http_listen_tls_cfg"),
        "std.http.serve_dir" => Some("zz_http_serve_dir"),
        "std.http.serve_dir_at" => Some("zz_http_serve_dir_at"),
        "std.http.hijack" => Some("zz_http_hijack"),
        "std.http.test" => Some("zz_http_test"),
        "std.http.test_req" => Some("zz_http_test_req"),
        "std.http.handle" => Some("zz_http_handle"),
        "std.http.respond" => Some("zz_http_respond"),
        "std.http.param" => Some("zz_http_param"),
        "std.http.query" => Some("zz_http_query"),
        "std.http.header" => Some("zz_http_header"),
        "std.http.body_json" => Some("zz_http_body_json"),
        "std.http.body_form" => Some("zz_http_body_form"),
        "std.http.body_bytes" => Some("zz_http_body_bytes"),
        // http Response methods.
        "std.http.status" => Some("zz_http_response_status"),
        "std.http.text" => Some("zz_http_response_text"),
        "std.http.json" => Some("zz_http_response_json"),
        "std.http.headers" => Some("zz_http_response_headers"),
        // http request functions.
        "std.http.get" => Some("zz_http_get"),
        "std.http.delete" => Some("zz_http_delete"),
        "std.http.post" => Some("zz_http_post"),
        "std.http.put" => Some("zz_http_put"),
        "std.http.fetch" => Some("zz_http_fetch"),
        "std.http.fetch_insecure" => Some("zz_http_fetch_insecure"),
        "std.http.post_json" => Some("zz_http_post_json"),
        _ => None,
    }
}
