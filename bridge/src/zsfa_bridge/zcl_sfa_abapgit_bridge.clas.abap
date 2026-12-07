CLASS zcl_sfa_abapgit_bridge DEFINITION
  PUBLIC
  FINAL
  CREATE PUBLIC.

  PUBLIC SECTION.

    "! 桥版本：每次桥类变更递增；网关据此提示重装（BRIDGE_VERSION_STALE）
    CONSTANTS c_bridge_version TYPE string VALUE `1.0.3`.

    "! EV_CODE 语义（网关侧映射：0→200，2→401，3→409，4→404，5→400，其余→500）。
    "! 细分错误键经 EV_RESULT JSON 的 error 字段传递（REPO_NOT_FOUND 等）。
    CONSTANTS:
      BEGIN OF c_code,
        ok       TYPE i VALUE 0,
        "! BRIDGE_ERROR——zcx 原文透传，绝不吞
        generic  TYPE i VALUE 1,
        "! REPO_AUTH_FAILED——abapGit 无头模式凭据缺失/被拒
        auth     TYPE i VALUE 2,
        "! PUSH_CONFLICT / PACKAGE_OCCUPIED / REPO_URL_EXISTS / REPO_ONLINE
        conflict TYPE i VALUE 3,
        "! REPO_NOT_FOUND / PULL_NO_REPO / PULL_REPO_OFFLINE / PUSH_REPO_OFFLINE
        notfound TYPE i VALUE 4,
        "! BRIDGE_BAD_REQUEST——参数缺失/非法
        request  TYPE i VALUE 5,
      END OF c_code.

    "! 类型化错误的文本前缀：raise_sfa 产出 `SFAERR|<KEY>|<MESSAGE>`，
    "! dispatch 解析回结构化信封；不带前缀的 zcx 一律 generic + 原文透传
    CONSTANTS c_err_prefix TYPE string VALUE `SFAERR|`.

    "! 唯一分发入口（Z_SFA_BRIDGE FM 调用；协议：JSON in / JSON out）
    CLASS-METHODS dispatch
      IMPORTING
        !iv_op      TYPE string
        !iv_payload TYPE string DEFAULT `{}`
      EXPORTING
        !ev_result  TYPE string
        !ev_code    TYPE i.

  PRIVATE SECTION.

    "! abapGit 文件（本地别名，少写全限定名）
    TYPES ty_files_tt TYPE zif_abapgit_git_definitions=>ty_files_tt.

    " ---- 编排骨架 ----
    CLASS-METHODS handle_op
      IMPORTING
        !iv_op        TYPE string
        !ii_in        TYPE REF TO zif_abapgit_ajson
      RETURNING
        VALUE(rv_out) TYPE string
      RAISING
        zcx_abapgit_exception.

    " ---- JSON 辅助（ajson 公共 API）----
    CLASS-METHODS parse_in
      IMPORTING
        !iv_payload      TYPE string
      RETURNING
        VALUE(ri_in)     TYPE REF TO zif_abapgit_ajson
      RAISING
        zcx_abapgit_exception.
    CLASS-METHODS js_str
      IMPORTING
        !ii_in   TYPE REF TO zif_abapgit_ajson
        !iv_path TYPE string
      RETURNING
        VALUE(rv_val) TYPE string.
    CLASS-METHODS js_bool
      IMPORTING
        !ii_in   TYPE REF TO zif_abapgit_ajson
        !iv_path TYPE string
        !iv_default TYPE abap_bool DEFAULT abap_false
      RETURNING
        VALUE(rv_val) TYPE abap_bool.
    CLASS-METHODS out_new
      RETURNING
        VALUE(ri_out) TYPE REF TO zif_abapgit_ajson.
    CLASS-METHODS str_to_xstr
      IMPORTING
        !iv_b64        TYPE string
      RETURNING
        VALUE(rv_xstr) TYPE xstring
      RAISING
        zcx_abapgit_exception.

    " ---- 类型化错误（文本前缀协议）----
    CLASS-METHODS raise_sfa
      IMPORTING
        !iv_key TYPE string
        !iv_msg TYPE string
      RAISING
        zcx_abapgit_exception.

    " ---- repo 定位 / 凭据注入 ----
    CLASS-METHODS repo_by_package
      IMPORTING
        !iv_package    TYPE devclass
      RETURNING
        VALUE(ri_repo) TYPE REF TO zif_abapgit_repo
      RAISING
        zcx_abapgit_exception.
    CLASS-METHODS inject_auth
      IMPORTING
        !ii_in  TYPE REF TO zif_abapgit_ajson
        !iv_url TYPE string
      RAISING
        zcx_abapgit_exception.
    CLASS-METHODS clear_auth.

    " ---- 文件集编解码 ----
    CLASS-METHODS read_files
      IMPORTING
        !ii_in         TYPE REF TO zif_abapgit_ajson
      RETURNING
        VALUE(rt_files) TYPE ty_files_tt
      RAISING
        zcx_abapgit_exception.
    CLASS-METHODS write_files
      IMPORTING
        !ii_out   TYPE REF TO zif_abapgit_ajson
        !iv_base  TYPE string
        !it_files TYPE ty_files_tt
      RAISING
        zcx_abapgit_ajson_error.

    " ---- log 落 JSON（exception 引用字段绝不内插——STRG 坑）----
    CLASS-METHODS write_log
      IMPORTING
        !ii_out TYPE REF TO zif_abapgit_ajson
        !ii_log TYPE REF TO zif_abapgit_log
      RAISING
        zcx_abapgit_ajson_error.

    " ---- deserialize 决策自动全 yes（GUI 确认对话框的机器版）----
    CLASS-METHODS answer_checks
      CHANGING
        !cs_checks TYPE zif_abapgit_definitions=>ty_deserialize_checks.

    " ---- 上游 dot 文件瞬态修补（pull 的语言版本注入）----
    CLASS-METHODS patch_remote_dot
      IMPORTING
        !ii_repo      TYPE REF TO zif_abapgit_repo
        !iv_lang_vers TYPE string
      RAISING
        zcx_abapgit_exception.

    " ---- 错误信封手工拼接的最小转义（结果主体走 ajson，无需此函数）----
    CLASS-METHODS escape_json
      IMPORTING
        !iv_text       TYPE string
      RETURNING
        VALUE(rv_json) TYPE string.

    " ---- 各 op（一 op 一方法；签名统一 IMPORTING ii_in RETURNING JSON）----
    CLASS-METHODS op_bridge_info
      RETURNING
        VALUE(rv_out) TYPE string
      RAISING
        zcx_abapgit_ajson_error.
    CLASS-METHODS op_serialize
      IMPORTING
        !ii_in        TYPE REF TO zif_abapgit_ajson
      RETURNING
        VALUE(rv_out) TYPE string
      RAISING
        zcx_abapgit_exception.
    CLASS-METHODS op_import_files
      IMPORTING
        !ii_in        TYPE REF TO zif_abapgit_ajson
      RETURNING
        VALUE(rv_out) TYPE string
      RAISING
        zcx_abapgit_exception.
    CLASS-METHODS op_pull
      IMPORTING
        !ii_in        TYPE REF TO zif_abapgit_ajson
      RETURNING
        VALUE(rv_out) TYPE string
      RAISING
        zcx_abapgit_exception.
    CLASS-METHODS op_repo_list
      RETURNING
        VALUE(rv_out) TYPE string
      RAISING
        zcx_abapgit_exception.
    CLASS-METHODS op_repo_add
      IMPORTING
        !ii_in        TYPE REF TO zif_abapgit_ajson
      RETURNING
        VALUE(rv_out) TYPE string
      RAISING
        zcx_abapgit_exception.
    CLASS-METHODS op_repo_status
      IMPORTING
        !ii_in        TYPE REF TO zif_abapgit_ajson
      RETURNING
        VALUE(rv_out) TYPE string
      RAISING
        zcx_abapgit_exception.
    CLASS-METHODS op_repo_delete
      IMPORTING
        !ii_in        TYPE REF TO zif_abapgit_ajson
      RETURNING
        VALUE(rv_out) TYPE string
      RAISING
        zcx_abapgit_exception.
    CLASS-METHODS op_push
      IMPORTING
        !ii_in        TYPE REF TO zif_abapgit_ajson
      RETURNING
        VALUE(rv_out) TYPE string
      RAISING
        zcx_abapgit_exception.

ENDCLASS.



CLASS zcl_sfa_abapgit_bridge IMPLEMENTATION.


  METHOD dispatch.

    CLEAR: ev_result, ev_code.
    ev_code = c_code-generic.

    " 载荷解析失败属调用方请求错误（网关 JSON 面已校验，此处兜底）
    DATA lo_in TYPE REF TO zif_abapgit_ajson.
    TRY.
        lo_in = parse_in( iv_payload ).
      CATCH zcx_abapgit_exception.
        ev_code = c_code-request.
        ev_result = '{"ok":false,"error":"BRIDGE_BAD_REQUEST","message":"payload is not valid JSON"}'.
        RETURN.
    ENDTRY.

    TRY.
        ev_result = handle_op( iv_op = iv_op ii_in = lo_in ).
        ev_code = c_code-ok.
      CATCH zcx_abapgit_exception INTO DATA(lx).
        " 类型化（SFAERR|KEY|MSG）→ 结构化信封；其余 zcx 原文透传为 generic
        DATA lv_text TYPE string.
        lv_text = lx->get_text( ).
        IF lv_text CS c_err_prefix.
          DATA lv_rest TYPE string.
          DATA lv_key TYPE string.
          lv_rest = lv_text+7.
          SPLIT lv_rest AT '|' INTO lv_key lv_rest.
          CONDENSE lv_key.
          CASE lv_key.
            WHEN 'AUTH_REQUIRED'.
              ev_code = c_code-auth.
            WHEN 'PUSH_CONFLICT' OR 'PACKAGE_OCCUPIED' OR 'REPO_URL_EXISTS'
              OR 'REPO_ONLINE'.
              ev_code = c_code-conflict.
            WHEN 'REPO_NOT_FOUND' OR 'PULL_NO_REPO' OR 'PULL_REPO_OFFLINE'
              OR 'PUSH_REPO_OFFLINE'.
              ev_code = c_code-notfound.
            WHEN 'BRIDGE_BAD_REQUEST'.
              ev_code = c_code-request.
            WHEN OTHERS.
              ev_code = c_code-generic.
          ENDCASE.
          ev_result = '{"ok":false,"error":"' && lv_key
            && '","message":'
            && escape_json( lv_rest ) && '}'.
        ELSE.
          " 上游原文照录（BRIDGE_ERROR 契约：payload 带上游原文，绝不吞）
          ev_code = c_code-generic.
          ev_result = '{"ok":false,"error":"BRIDGE_ERROR","message":'
            && escape_json( lv_text ) && '}'.
        ENDIF.
      CATCH cx_root INTO DATA(lx_root).
        " 兜底：ajson 等非 zcx 异常也转结构化（含类名，定位漂移）
        ev_code = c_code-generic.
        ev_result = '{"ok":false,"error":"BRIDGE_ERROR","message":'
          && escape_json( lx_root->get_text( ) )
          && ',"class":'
          && escape_json( cl_abap_classdescr=>describe_by_object_ref( lx_root )->get_relative_name( ) )
          && '}'.
    ENDTRY.

    " 凭据卫生：本调用注入的会话内存凭据用后即清（login_manager 是会话表，
    " RFC 会话常驻池化连接，不清会在 ABAP 侧滞留）
    clear_auth( ).

  ENDMETHOD.


  METHOD handle_op.

    CASE iv_op.
      WHEN 'bridge_info'.
        rv_out = op_bridge_info( ).
      WHEN 'serialize'.
        rv_out = op_serialize( ii_in ).
      WHEN 'import_files'.
        rv_out = op_import_files( ii_in ).
      WHEN 'pull'.
        rv_out = op_pull( ii_in ).
      WHEN 'repo_list'.
        rv_out = op_repo_list( ).
      WHEN 'repo_add'.
        rv_out = op_repo_add( ii_in ).
      WHEN 'repo_status'.
        rv_out = op_repo_status( ii_in ).
      WHEN 'repo_delete'.
        rv_out = op_repo_delete( ii_in ).
      WHEN 'push'.
        rv_out = op_push( ii_in ).
      WHEN OTHERS.
        raise_sfa( iv_key = 'BRIDGE_BAD_REQUEST'
                   iv_msg = |unknown op { iv_op }| ).
    ENDCASE.

  ENDMETHOD.


  METHOD parse_in.

    IF iv_payload IS INITIAL.
      ri_in = zcl_abapgit_ajson=>parse( iv_json = `{ }` ).
    ELSE.
      ri_in = zcl_abapgit_ajson=>parse( iv_json = iv_payload ).
    ENDIF.

  ENDMETHOD.


  METHOD js_str.

    TRY.
        rv_val = ii_in->get_string( iv_path ).
      CATCH cx_root.
        CLEAR rv_val.
    ENDTRY.

  ENDMETHOD.


  METHOD js_bool.

    TRY.
        IF ii_in->exists( iv_path ).
          rv_val = ii_in->get_boolean( iv_path ).
        ELSE.
          rv_val = iv_default.
        ENDIF.
      CATCH cx_root.
        rv_val = iv_default.
    ENDTRY.

  ENDMETHOD.


  METHOD out_new.

    ri_out = zcl_abapgit_ajson=>new( ).

  ENDMETHOD.


  METHOD str_to_xstr.

    " 文件载荷 base64(xstring) 协议；解码失败属载荷损坏 → 请求错误
    TRY.
        rv_xstr = cl_web_http_utility=>decode_x_base64( iv_b64 ).
      CATCH cx_root.
        raise_sfa( iv_key = 'BRIDGE_BAD_REQUEST'
                   iv_msg = 'file data is not valid base64' ).
    ENDTRY.

  ENDMETHOD.


  METHOD raise_sfa.

    zcx_abapgit_exception=>raise( iv_text = c_err_prefix && iv_key && '|' && iv_msg ).

  ENDMETHOD.


  METHOD repo_by_package.

    DATA lo_repo TYPE REF TO zif_abapgit_repo.
    DATA lv_reason TYPE string.

    " 会话级单例失效：RFC 池复用同一 ABAP 会话时，repo_srv 的实例缓存
    " （含 mt_local 文件清单）会跨调用存活——status/push 读到上一拉的旧
    " 字节（2026-12-08 实证）。init 清缓存 → 每次调用重新从库装 repo，
    " get_files_local/get_files_remote 都走活数据。
    zcl_abapgit_repo_srv=>get_instance( )->init( ).

    zcl_abapgit_repo_srv=>get_instance( )->get_repo_from_package(
      EXPORTING iv_package    = iv_package
                iv_ign_subpkg = abap_true
      IMPORTING ei_repo       = lo_repo
                ev_reason     = lv_reason ).

    IF lo_repo IS NOT BOUND.
      raise_sfa( iv_key = 'REPO_NOT_FOUND'
                 iv_msg = |no abapGit repo on package { iv_package }; { lv_reason }| ).
    ENDIF.

    ri_repo = lo_repo.

  ENDMETHOD.


  METHOD inject_auth.

    " per-call 凭据注入：网关每次调用随载荷携带（auth 块），桥内写进会话
    " 内存表（login_manager，键=repo URL），用后 dispatch 统一 clear。永不落库。
    " 无 auth 块 = 本调用不带凭据（公开仓库零配置路径）
    IF ii_in->exists( '/auth' ) = abap_false.
      RETURN.
    ENDIF.

    DATA lv_type TYPE string.
    lv_type = js_str( ii_in = ii_in iv_path = '/auth/type' ).
    " type 为空 = 网关传了 auth:null（键存在但无凭据，serde None 序列化形态）
    " → 视同无凭据，走公开仓库零配置路径
    IF lv_type IS INITIAL.
      RETURN.
    ENDIF.

    TRY.
        CASE lv_type.
          WHEN 'basic'.
            DATA(lv_auth) = zcl_abapgit_login_manager=>set_basic(
              iv_uri      = iv_url
              iv_username = js_str( ii_in = ii_in iv_path = '/auth/user' )
              iv_password = js_str( ii_in = ii_in iv_path = '/auth/password' ) ).
          WHEN 'bearer'.
            lv_auth = zcl_abapgit_login_manager=>set_bearer(
              iv_uri   = iv_url
              iv_token = js_str( ii_in = ii_in iv_path = '/auth/token' ) ).
          WHEN OTHERS.
            raise_sfa( iv_key = 'AUTH_REQUIRED'
                       iv_msg = |unsupported auth type "{ lv_type }" (basic\|bearer)| ).
        ENDCASE.
      CATCH zcx_abapgit_exception INTO DATA(lx).
        raise_sfa( iv_key = 'AUTH_REQUIRED' iv_msg = lx->get_text( ) ).
    ENDTRY.

  ENDMETHOD.


  METHOD clear_auth.

    TRY.
        zcl_abapgit_login_manager=>clear( ).
      CATCH cx_root ##NO_HANDLER.
        " 清理失败不影响调用结果（凭据残留只影响同一 ABAP 会话）
    ENDTRY.

  ENDMETHOD.


  METHOD read_files.

    " payload.files: [{path, filename, data_b64}] → ty_files_tt
    " 纪律（v0.26 实证）：路径必须 /src/ 起始；sha1 必填（blob 哈希）
    DATA lt_names TYPE string_table.
    TRY.
        lt_names = ii_in->members( '/files' ).
      CATCH cx_root.
        lt_names = VALUE #( ).
    ENDTRY.

    DATA lv_b64 TYPE string.
    DATA lv_path TYPE string.
    DATA lv_name TYPE string.
    DATA ls_file TYPE zif_abapgit_git_definitions=>ty_file.
    LOOP AT lt_names INTO lv_path.
      lv_name = js_str( ii_in = ii_in iv_path = |/files/{ lv_path }/filename| ).
      IF lv_name IS INITIAL.
        raise_sfa( iv_key = 'BRIDGE_BAD_REQUEST'
                   iv_msg = |file entry { lv_path } has no filename| ).
      ENDIF.
      lv_b64 = js_str( ii_in = ii_in iv_path = |/files/{ lv_path }/data_b64| ).
      ls_file-path     = js_str( ii_in = ii_in iv_path = |/files/{ lv_path }/path| ).
      IF ls_file-path IS INITIAL.
        ls_file-path = '/src/'.
      ENDIF.
      ls_file-filename = lv_name.
      ls_file-data     = str_to_xstr( lv_b64 ).
      ls_file-sha1     = zcl_abapgit_hash=>sha1(
        iv_type = 'blob' iv_data = ls_file-data ).
      APPEND ls_file TO rt_files.
      CLEAR ls_file.
    ENDLOOP.

    IF rt_files IS INITIAL.
      raise_sfa( iv_key = 'BRIDGE_BAD_REQUEST' iv_msg = 'files is empty' ).
    ENDIF.

  ENDMETHOD.


  METHOD write_files.

    " ty_files_tt → [{path, filename, data_b64, sha1}]
    ii_out->touch_array( iv_base ).
    LOOP AT it_files INTO DATA(ls_file).
      DATA(lo_obj) = out_new( ).
      lo_obj->set( iv_path = '/path' iv_val = ls_file-path ).
      lo_obj->set( iv_path = '/filename' iv_val = ls_file-filename ).
      lo_obj->set( iv_path = '/sha1' iv_val = ls_file-sha1 ).
      lo_obj->set( iv_path = '/data_b64'
                   iv_val = cl_web_http_utility=>encode_x_base64( ls_file-data ) ).
      ii_out->push( iv_path = iv_base iv_val = lo_obj ).
    ENDLOOP.

  ENDMETHOD.


  METHOD write_log.

    " zif_abapgit_log~get_messages 的 exception 字段是对象引用——只回显标量
    " 组件（v0.26 classrun STRG dump 实证坑，在桥内用白名单字段根治）
    DATA(lt_msgs) = ii_log->get_messages( ).
    ii_out->touch_array( '/log' ).
    LOOP AT lt_msgs INTO DATA(ls_msg).
      DATA(lo_row) = out_new( ).
      lo_row->set( iv_path = '/type' iv_val = ls_msg-type ).
      lo_row->set( iv_path = '/text' iv_val = ls_msg-text ).
      IF ls_msg-obj_type IS NOT INITIAL.
        lo_row->set( iv_path = '/obj_type' iv_val = ls_msg-obj_type ).
      ENDIF.
      IF ls_msg-obj_name IS NOT INITIAL.
        lo_row->set( iv_path = '/obj_name' iv_val = ls_msg-obj_name ).
      ENDIF.
      ii_out->push( iv_path = '/log' iv_val = lo_row ).
    ENDLOOP.

    CASE ii_log->get_status( ).
      WHEN zif_abapgit_log=>c_status-ok.
        ii_out->set( iv_path = '/log_status' iv_val = 'S' ).
      WHEN zif_abapgit_log=>c_status-warning.
        ii_out->set( iv_path = '/log_status' iv_val = 'W' ).
      WHEN OTHERS.
        ii_out->set( iv_path = '/log_status' iv_val = 'E' ).
    ENDCASE.

  ENDMETHOD.


  METHOD answer_checks.

    " 覆盖/删除/数据丢失决策全部 yes——GUI 确认对话框的自动版；
    " delete_tabl_with_data 是「删带数据的表」红线，也按 yes 并在结果中
    " 由 log 明示（agent 驱动语义与 GUI 逐项确认的差异在网关文档标注）
    FIELD-SYMBOLS <ow> LIKE LINE OF cs_checks-overwrite.
    LOOP AT cs_checks-overwrite ASSIGNING <ow>.
      <ow>-decision = zif_abapgit_definitions=>c_yes.
    ENDLOOP.
    LOOP AT cs_checks-warning_package ASSIGNING <ow>.
      <ow>-decision = zif_abapgit_definitions=>c_yes.
    ENDLOOP.
    LOOP AT cs_checks-data_loss ASSIGNING <ow>.
      <ow>-decision = zif_abapgit_definitions=>c_yes.
    ENDLOOP.
    LOOP AT cs_checks-delete_tabl_with_data ASSIGNING <ow>.
      <ow>-decision = zif_abapgit_definitions=>c_yes.
    ENDLOOP.

  ENDMETHOD.


  METHOD patch_remote_dot.

    " pull 的语言版本瞬态修补：deserialize 开头 find_remote_dot_abapgit 会用
    " 上游 .abapgit.xml 覆盖 repo dot 并 COMMIT（上游普遍缺 ABAP_LANGUAGE_VERSION
    " → 对象按 standard 建 → 云 SC 激活报 DD_ABAP_LANG_VERS）。直接改 mt_remote
    " 里的 dot 文件，deserialize 落库的就是修补后的值（v0.26 模板实证同款）
    IF iv_lang_vers IS INITIAL.
      RETURN.
    ENDIF.

    DATA(lt_remote) = ii_repo->get_files_remote( ).

    READ TABLE lt_remote INTO DATA(ls_dot)
      WITH KEY path = '/' filename = '.abapgit.xml'.
    IF sy-subrc <> 0.
      RETURN. " 上游无 dot 文件：不修补（deserialize 不覆盖 repo dot）
    ENDIF.

    DATA lv_dot TYPE string.
    lv_dot = cl_abap_codepage=>convert_from( ls_dot-data ).

    " 上游是 asx 仓文件形态（</DATA> 收尾）；持久化序列化形态（</DOT_ABAPGIT>）
    " 也兜底——两种锚点任一命中即注入
    REPLACE '</DOT_ABAPGIT>' IN lv_dot
      WITH |<ABAP_LANGUAGE_VERSION>{ iv_lang_vers }</ABAP_LANGUAGE_VERSION></DOT_ABAPGIT>|.
    IF sy-subrc <> 0.
      REPLACE '</DATA>' IN lv_dot
        WITH |<ABAP_LANGUAGE_VERSION>{ iv_lang_vers }</ABAP_LANGUAGE_VERSION></DATA>|.
    ENDIF.
    IF sy-subrc <> 0.
      RETURN.
    ENDIF.

    ls_dot-data = cl_abap_codepage=>convert_to( lv_dot ).
    ls_dot-sha1 = zcl_abapgit_hash=>sha1( iv_type = 'blob' iv_data = ls_dot-data ).
    MODIFY TABLE lt_remote FROM ls_dot.
    ii_repo->set_files_remote( it_files = lt_remote ).

  ENDMETHOD.


  METHOD op_bridge_info.

    DATA(lo_out) = out_new( ).
    lo_out->set( iv_path = '/ok' iv_val = abap_true ).
    lo_out->set( iv_path = '/bridge_version' iv_val = c_bridge_version ).
    lo_out->set( iv_path = '/abapgit_version'
                 iv_val = zif_abapgit_version=>c_abap_version ).
    rv_out = lo_out->stringify( ).

  ENDMETHOD.


  METHOD op_serialize.

    " 单对象序列化（网关 export_object 引擎=abapgit 的后端）
    DATA ls_item TYPE zif_abapgit_definitions=>ty_item.
    ls_item-obj_type = to_upper( js_str( ii_in = ii_in iv_path = '/type' ) ).
    ls_item-obj_name = to_upper( js_str( ii_in = ii_in iv_path = '/name' ) ).
    IF ls_item-obj_type IS INITIAL OR ls_item-obj_name IS INITIAL.
      raise_sfa( iv_key = 'BRIDGE_BAD_REQUEST'
                 iv_msg = 'serialize requires /type and /name' ).
    ENDIF.

    DATA(ls_res) = zcl_abapgit_objects=>serialize(
      is_item         = ls_item
      io_i18n_params = zcl_abapgit_i18n_params=>new( ) ).

    DATA(lo_out) = out_new( ).
    lo_out->set( iv_path = '/ok' iv_val = abap_true ).
    lo_out->set( iv_path = '/obj_type' iv_val = ls_item-obj_type ).
    lo_out->set( iv_path = '/obj_name' iv_val = ls_item-obj_name ).
    write_files( ii_out = lo_out iv_base = '/files' it_files = ls_res-files ).
    rv_out = lo_out->stringify( ).

  ENDMETHOD.


  METHOD op_import_files.

    " files 模式反序列化（网关 import_object 引擎=abapgit 的后端）：
    " 无 repo→建离线临时 repo(随建随删)；有离线 repo→复用(GUI Import-zip 语义)；
    " 有在线 repo→拒绝（保 git 绑定 repo 的远端态）
    DATA lv_pkg TYPE devclass.
    lv_pkg = to_upper( js_str( ii_in = ii_in iv_path = '/package' ) ).
    IF lv_pkg IS INITIAL.
      raise_sfa( iv_key = 'BRIDGE_BAD_REQUEST' iv_msg = 'import_files requires /package' ).
    ENDIF.

    DATA lt_files TYPE ty_files_tt.
    lt_files = read_files( ii_in ).

    DATA lo_srv TYPE REF TO zif_abapgit_repo_srv.
    DATA lo_repo TYPE REF TO zif_abapgit_repo.
    DATA lv_own TYPE abap_bool VALUE abap_false.
    DATA lv_reason TYPE string.

    lo_srv = zcl_abapgit_repo_srv=>get_instance( ).
    lo_srv->get_repo_from_package(
      EXPORTING iv_package    = lv_pkg
                iv_ign_subpkg = abap_true
      IMPORTING ei_repo       = lo_repo
                ev_reason     = lv_reason ).

    IF lo_repo IS BOUND.
      IF lo_repo->is_offline( ) = abap_true.
        lo_repo->set_files_remote( it_files = lt_files ).
      ELSE.
        raise_sfa( iv_key = 'REPO_ONLINE'
                   iv_msg = |package { lv_pkg } has an online repo (git-bound); files mode refused| ).
      ENDIF.
    ELSE.
      lo_repo = lo_srv->new_offline( iv_name = CONV #( lv_pkg ) iv_package = lv_pkg ).
      lv_own = abap_true.
      lo_repo->set_files_remote( it_files = lt_files ).
    ENDIF.

    " 语言版本直设（离线 repo 无上游 dot 覆盖问题）
    DATA(lv_lang_vers) = js_str( ii_in = ii_in iv_path = '/lang_version' ).
    IF lv_lang_vers IS NOT INITIAL.
      DATA(lo_dot) = lo_repo->get_dot_abapgit( ).
      lo_dot->set_abap_language_version( lv_lang_vers ).
      lo_repo->set_dot_abapgit( lo_dot ).
    ENDIF.

    DATA(ls_checks) = lo_repo->deserialize_checks( ).
    answer_checks( CHANGING cs_checks = ls_checks ).
    DATA(lo_log) = lo_repo->create_new_log( 'sfa-import' ).
    lo_repo->deserialize( is_checks = ls_checks ii_log = lo_log ).

    DATA(lo_out) = out_new( ).
    lo_out->set( iv_path = '/ok' iv_val = abap_true ).
    lo_out->set( iv_path = '/mode' iv_val = 'files' ).
    lo_out->set( iv_path = '/package' iv_val = lv_pkg ).
    lo_out->set( iv_path = '/repo' iv_val = COND string(
      WHEN lv_own = abap_true THEN 'CREATED' ELSE 'REUSED' ) ).
    write_log( ii_out = lo_out ii_log = lo_log ).

    IF lv_own = abap_true.
      TRY.
          lo_srv->delete( lo_repo ).
        CATCH cx_root INTO DATA(lx_del).
          lo_out->set( iv_path = '/repo_delete_warning'
                       iv_val = lx_del->get_text( ) ).
      ENDTRY.
    ENDIF.

    rv_out = lo_out->stringify( ).

  ENDMETHOD.


  METHOD op_pull.

    " pull：包上已有在线 repo → refresh 拉远端全量 → GUI Pull 同款
    "（repo_pull 处理删除决策 + deserialize）；入参文件集被忽略
    DATA lv_pkg TYPE devclass.
    lv_pkg = to_upper( js_str( ii_in = ii_in iv_path = '/package' ) ).
    IF lv_pkg IS INITIAL.
      raise_sfa( iv_key = 'BRIDGE_BAD_REQUEST' iv_msg = 'pull requires /package' ).
    ENDIF.

    DATA(lo_repo) = repo_by_package( lv_pkg ).

    IF lo_repo->is_offline( ) = abap_true.
      raise_sfa( iv_key = 'PULL_REPO_OFFLINE'
                 iv_msg = |package { lv_pkg } has an offline repo; pull requires online| ).
    ENDIF.

    DATA(lo_online) = CAST zif_abapgit_repo_online( lo_repo ).
    inject_auth( ii_in = ii_in iv_url = lo_online->get_url( ) ).

    lo_repo->refresh( ).
    patch_remote_dot( ii_repo = lo_repo iv_lang_vers =
      js_str( ii_in = ii_in iv_path = '/lang_version' ) ).

    DATA(ls_checks) = lo_repo->deserialize_checks( ).
    answer_checks( CHANGING cs_checks = ls_checks ).
    DATA(lo_log) = lo_repo->create_new_log( 'sfa-pull' ).

    " 本构建无 zcl_abapgit_repo_factory/get_repo_pull——GUI pull 语义 =
    " refresh(拉远端) + deserialize_checks + decisions + deserialize，
    " 与 services_repo=>gui_deserialize/real_deserialize 同构
    lo_repo->deserialize( is_checks = ls_checks ii_log = lo_log ).

    DATA(lo_out) = out_new( ).
    lo_out->set( iv_path = '/ok' iv_val = abap_true ).
    lo_out->set( iv_path = '/mode' iv_val = 'pull' ).
    lo_out->set( iv_path = '/package' iv_val = lv_pkg ).
    lo_out->set( iv_path = '/url' iv_val = lo_online->get_url( ) ).
    write_log( ii_out = lo_out ii_log = lo_log ).
    rv_out = lo_out->stringify( ).

  ENDMETHOD.


  METHOD op_repo_list.

    DATA(lo_out) = out_new( ).
    lo_out->set( iv_path = '/ok' iv_val = abap_true ).
    lo_out->touch_array( '/repos' ).

    DATA(lt_list) = zcl_abapgit_repo_srv=>get_instance( )->list( ).
    LOOP AT lt_list INTO DATA(lo_repo).
      DATA(lo_row) = out_new( ).
      lo_row->set( iv_path = '/key' iv_val = lo_repo->get_key( ) ).
      lo_row->set( iv_path = '/name' iv_val = lo_repo->get_name( ) ).
      lo_row->set( iv_path = '/package' iv_val = lo_repo->get_package( ) ).
      lo_row->set( iv_path = '/offline'
                   iv_val = lo_repo->is_offline( ) ).
      IF lo_repo->is_offline( ) = abap_false.
        DATA(lo_online) = CAST zif_abapgit_repo_online( lo_repo ).
        lo_row->set( iv_path = '/url' iv_val = lo_online->get_url( ) ).
        lo_row->set( iv_path = '/branch'
                     iv_val = lo_online->get_selected_branch( ) ).
      ENDIF.
      lo_row->set( iv_path = '/head_branch' iv_val = lo_repo->ms_data-head_branch ).
      lo_row->set( iv_path = '/created_by' iv_val = lo_repo->ms_data-created_by ).
      lo_row->set( iv_path = '/created_at'
                   iv_val = |{ lo_repo->ms_data-created_at TIMESTAMP = ISO }| ).
      TRY.
          DATA(lo_dot) = lo_repo->get_dot_abapgit( ).
          lo_row->set( iv_path = '/folder_logic'
                       iv_val = lo_dot->get_folder_logic( ) ).
          lo_row->set( iv_path = '/abap_language_version'
                       iv_val = lo_dot->get_abap_language_version( ) ).
        CATCH zcx_abapgit_exception ##NO_HANDLER.
          " dot 读取失败不阻塞列表（异常形态的 repo 元数据缺失）
      ENDTRY.
      lo_out->push( iv_path = '/repos' iv_val = lo_row ).
    ENDLOOP.

    rv_out = lo_out->stringify( ).

  ENDMETHOD.


  METHOD op_repo_add.

    " 注册在线 repo：预检（包占用/URL 已装）→ new_online 全流程自包含
    "（分支解析网络调用→落库 COMMIT→首连 refresh→失败自动补偿删除）
    DATA(lv_url) = condense( js_str( ii_in = ii_in iv_path = '/url' ) ).
    DATA lv_pkg TYPE devclass.
    lv_pkg = to_upper( js_str( ii_in = ii_in iv_path = '/package' ) ).
    IF lv_url IS INITIAL OR lv_pkg IS INITIAL.
      raise_sfa( iv_key = 'BRIDGE_BAD_REQUEST'
                 iv_msg = 'repo_add requires /url and /package' ).
    ENDIF.

    DATA lo_srv TYPE REF TO zif_abapgit_repo_srv.
    DATA lo_repo TYPE REF TO zif_abapgit_repo.
    DATA lv_reason TYPE string.
    lo_srv = zcl_abapgit_repo_srv=>get_instance( ).

    lo_srv->get_repo_from_package(
      EXPORTING iv_package    = lv_pkg
                iv_ign_subpkg = abap_true
      IMPORTING ei_repo       = lo_repo
                ev_reason     = lv_reason ).
    IF lo_repo IS BOUND.
      raise_sfa( iv_key = 'PACKAGE_OCCUPIED'
                 iv_msg = |package { lv_pkg } already has a repo ({ lv_reason })| ).
    ENDIF.

    IF lo_srv->is_repo_installed( iv_url = lv_url ) = abap_true.
      raise_sfa( iv_key = 'REPO_URL_EXISTS'
                 iv_msg = |URL { lv_url } is already installed in this system| ).
    ENDIF.

    " 凭据先注入：new_online 首连 refresh（分支解析网络调用）在这里发生
    inject_auth( ii_in = ii_in iv_url = lv_url ).

    TRY.
        lo_repo = lo_srv->new_online(
          iv_url            = lv_url
          iv_branch_name    = js_str( ii_in = ii_in iv_path = '/branch' )
          iv_display_name   = js_str( ii_in = ii_in iv_path = '/name' )
          iv_package        = lv_pkg
          iv_folder_logic   = COND string(
            WHEN js_str( ii_in = ii_in iv_path = '/folder_logic' ) IS NOT INITIAL
            THEN js_str( ii_in = ii_in iv_path = '/folder_logic' )
            ELSE zif_abapgit_dot_abapgit=>c_folder_logic-full )
          iv_ign_subpkg     = js_bool( ii_in = ii_in iv_path = '/ign_subpkg' )
          iv_main_lang_only = js_bool( ii_in = ii_in iv_path = '/main_lang_only' )
          iv_abap_lang_vers = js_str( ii_in = ii_in iv_path = '/abap_lang_vers' ) ).
      CATCH cx_root INTO DATA(lx_add).
        " 失败补偿：new_online 中途抛异常时 repo 可能已落库（首连 refresh
        " 在落库之后）——按包再查一次，注销掉再抛原始异常（孤儿 repo 防线，
        " 2026-12-08 三个孤儿实证）
        DATA lo_orphan TYPE REF TO zif_abapgit_repo.
        DATA lv_orphan_reason TYPE string.
        CLEAR lo_orphan.
        lo_srv->get_repo_from_package(
          EXPORTING iv_package    = lv_pkg
                    iv_ign_subpkg = abap_true
          IMPORTING ei_repo       = lo_orphan
                    ev_reason     = lv_orphan_reason ).
        IF lo_orphan IS BOUND.
          TRY.
              lo_srv->delete( lo_orphan ).
            CATCH cx_root ##NO_HANDLER.
              " 补偿尽力而为——原始异常优先透传
          ENDTRY.
        ENDIF.
        RAISE EXCEPTION lx_add.
    ENDTRY.

    DATA(lo_out) = out_new( ).
    lo_out->set( iv_path = '/ok' iv_val = abap_true ).
    lo_out->set( iv_path = '/key' iv_val = lo_repo->get_key( ) ).
    lo_out->set( iv_path = '/package' iv_val = lo_repo->get_package( ) ).
    lo_out->set( iv_path = '/url' iv_val = lv_url ).
    rv_out = lo_out->stringify( ).

  ENDMETHOD.


  METHOD op_repo_status.

    " status：repo_status=>calculate 全量行 → match=false 行（默认）或全矩阵
    DATA lv_pkg TYPE devclass.
    lv_pkg = to_upper( js_str( ii_in = ii_in iv_path = '/package' ) ).
    IF lv_pkg IS INITIAL.
      raise_sfa( iv_key = 'BRIDGE_BAD_REQUEST' iv_msg = 'repo_status requires /package' ).
    ENDIF.

    DATA(lo_repo) = repo_by_package( lv_pkg ).

    IF js_bool( ii_in = ii_in iv_path = '/refresh' ) = abap_true.
      IF lo_repo->is_offline( ) = abap_false.
        inject_auth( ii_in = ii_in
                     iv_url = CAST zif_abapgit_repo_online( lo_repo )->get_url( ) ).
        lo_repo->refresh( ).
      ENDIF.
    ENDIF.

    DATA(lt_results) = zcl_abapgit_repo_status=>calculate( ii_repo = lo_repo ).

    " 行数上限：大仓库全矩阵会出几千行——默认只出 match=false，全矩阵
    " 也封顶并报 truncated
    CONSTANTS c_row_cap TYPE i VALUE 2000.
    DATA(lv_all) = js_bool( ii_in = ii_in iv_path = '/all' ).
    DATA(lv_cap) = c_row_cap.
    DATA(lv_truncated) = abap_false.

    DATA lo_out TYPE REF TO zif_abapgit_ajson.
    lo_out = out_new( ).
    lo_out->set( iv_path = '/ok' iv_val = abap_true ).
    lo_out->set( iv_path = '/package' iv_val = lv_pkg ).
    lo_out->set( iv_path = '/offline' iv_val = lo_repo->is_offline( ) ).
    lo_out->touch_array( '/rows' ).

    DATA lv_total TYPE i.
    DATA lv_changed TYPE i.
    DATA lv_added TYPE i.
    DATA lv_deleted TYPE i.
    DATA lv_inactive TYPE i.
    DATA lv_emitted TYPE i.

    LOOP AT lt_results INTO DATA(ls_row).
      lv_total = lv_total + 1.
      IF ls_row-inactive = abap_true.
        lv_inactive = lv_inactive + 1.
      ENDIF.
      IF ls_row-match = abap_false.
        lv_changed = lv_changed + 1.
      ENDIF.
      IF ls_row-lstate = 'A'.
        lv_added = lv_added + 1.
      ENDIF.
      IF ls_row-lstate = 'D'.
        lv_deleted = lv_deleted + 1.
      ENDIF.
      " 非 match 行（默认）或全矩阵都输出；行数按上限截断并如实标注
      IF lv_all = abap_false AND ls_row-match = abap_true.
        CONTINUE.
      ENDIF.
      lv_emitted = lv_emitted + 1.
      IF lv_emitted > lv_cap.
        lv_truncated = abap_true.
        EXIT.
      ENDIF.
      DATA(lo_row) = out_new( ).
      lo_row->set( iv_path = '/obj_type' iv_val = ls_row-obj_type ).
      lo_row->set( iv_path = '/obj_name' iv_val = ls_row-obj_name ).
      lo_row->set( iv_path = '/path' iv_val = ls_row-path ).
      lo_row->set( iv_path = '/filename' iv_val = ls_row-filename ).
      lo_row->set( iv_path = '/match' iv_val = ls_row-match ).
      lo_row->set( iv_path = '/lstate' iv_val = ls_row-lstate ).
      lo_row->set( iv_path = '/rstate' iv_val = ls_row-rstate ).
      lo_row->set( iv_path = '/inactive' iv_val = ls_row-inactive ).
      lo_row->set( iv_path = '/packmove' iv_val = ls_row-packmove ).
      lo_out->push( iv_path = '/rows' iv_val = lo_row ).
    ENDLOOP.

    lo_out->set( iv_path = '/counts/total' iv_val = lv_total ).
    lo_out->set( iv_path = '/counts/changed' iv_val = lv_changed ).
    lo_out->set( iv_path = '/counts/added' iv_val = lv_added ).
    lo_out->set( iv_path = '/counts/deleted' iv_val = lv_deleted ).
    lo_out->set( iv_path = '/counts/inactive' iv_val = lv_inactive ).
    lo_out->set( iv_path = '/counts/emitted' iv_val = lv_emitted ).
    lo_out->set( iv_path = '/truncated' iv_val = lv_truncated ).
    rv_out = lo_out->stringify( ).

  ENDMETHOD.


  METHOD op_repo_delete.

    " 注销 repo：上游 master 语义 = 纯元数据删除（persist 三表 + 收藏 +
    " 内存清单，COMMIT WORK 收口）。返回删除前包内对象数——网关据此实测
    " 安装版是否「疑连对象删」（§6 M1 验收）
    DATA lv_pkg TYPE devclass.
    lv_pkg = to_upper( js_str( ii_in = ii_in iv_path = '/package' ) ).
    IF lv_pkg IS INITIAL.
      raise_sfa( iv_key = 'BRIDGE_BAD_REQUEST' iv_msg = 'repo_delete requires /package' ).
    ENDIF.

    DATA(lo_repo) = repo_by_package( lv_pkg ).
    DATA(lv_objects) = lines( lo_repo->get_tadir_objects( ) ).
    DATA(lv_key) = lo_repo->get_key( ).

    zcl_abapgit_repo_srv=>get_instance( )->delete( lo_repo ).
    COMMIT WORK.

    DATA(lo_out) = out_new( ).
    lo_out->set( iv_path = '/ok' iv_val = abap_true ).
    lo_out->set( iv_path = '/package' iv_val = lv_pkg ).
    lo_out->set( iv_path = '/key' iv_val = lv_key ).
    lo_out->set( iv_path = '/objects_in_package' iv_val = lv_objects ).
    rv_out = lo_out->stringify( ).

  ENDMETHOD.


  METHOD op_push.

    " push：stage 构建（changed=stage_logic 机械翻译 / 显式清单）→
    " 在线 repo push（永不 force——上游 parent=当前远端头，远端领先即被拒）
    DATA lv_pkg TYPE devclass.
    lv_pkg = to_upper( js_str( ii_in = ii_in iv_path = '/package' ) ).
    IF lv_pkg IS INITIAL.
      raise_sfa( iv_key = 'BRIDGE_BAD_REQUEST' iv_msg = 'push requires /package' ).
    ENDIF.

    DATA(lo_repo) = repo_by_package( lv_pkg ).
    IF lo_repo->is_offline( ) = abap_true.
      raise_sfa( iv_key = 'PUSH_REPO_OFFLINE'
                 iv_msg = |package { lv_pkg } has an offline repo; push requires online| ).
    ENDIF.
    DATA(lo_online) = CAST zif_abapgit_repo_online( lo_repo ).
    inject_auth( ii_in = ii_in iv_url = lo_online->get_url( ) ).

    " commit 消息必填；author 缺省在网关侧（PUSH_NO_AUTHOR 400），桥内再兜底
    DATA(lv_comment) = js_str( ii_in = ii_in iv_path = '/message' ).
    IF lv_comment IS INITIAL.
      raise_sfa( iv_key = 'BRIDGE_BAD_REQUEST' iv_msg = 'push requires /message' ).
    ENDIF.

    DATA ls_comment TYPE zif_abapgit_git_definitions=>ty_comment.
    ls_comment-comment = lv_comment.
    ls_comment-committer-name = js_str( ii_in = ii_in iv_path = '/committer/name' ).
    ls_comment-committer-email = js_str( ii_in = ii_in iv_path = '/committer/email' ).
    ls_comment-author-name = js_str( ii_in = ii_in iv_path = '/author/name' ).
    ls_comment-author-email = js_str( ii_in = ii_in iv_path = '/author/email' ).
    IF ls_comment-author-name IS INITIAL.
      ls_comment-author-name = ls_comment-committer-name.
      ls_comment-author-email = ls_comment-committer-email.
    ENDIF.
    IF ls_comment-committer-name IS INITIAL.
      ls_comment-committer-name = ls_comment-author-name.
      ls_comment-committer-email = ls_comment-author-email.
    ENDIF.
    IF ls_comment-author-name IS INITIAL OR ls_comment-author-email IS INITIAL.
      raise_sfa( iv_key = 'BRIDGE_BAD_REQUEST'
                 iv_msg = 'push requires author{name,email} or committer{name,email}' ).
    ENDIF.
    " commit time 不设：is_comment-time 缺省时 abapGit 自动取
    " zcl_abapgit_git_time=>get_unix( )（epoch+时区格式，桥内不自造）

    " ---- stage 构建 ----
    DATA(lo_stage) = NEW zcl_abapgit_stage( ).

    " stage_logic 只调一次：changed 分支当机械翻译源；内容级冲突防护（下方）用 status
    DATA(ls_files) = zcl_abapgit_stage_logic=>get_stage_logic( )->get(
      ii_repo_online = lo_repo ).

    DATA(lv_files_mode) = js_str( ii_in = ii_in iv_path = '/files' ).
    IF lv_files_mode = 'changed' OR lv_files_mode IS INITIAL.
      " 机械翻译源：stage_logic 给出变更本地文件 + status；add 本地内容，
      " 本地已删的（只有 status 行）按 rm 舞台化
      LOOP AT ls_files-local INTO DATA(ls_li).
        READ TABLE ls_files-status INTO DATA(ls_st)
          WITH TABLE KEY path = ls_li-file-path filename = ls_li-file-filename.
        IF sy-subrc <> 0 OR ls_st-match = abap_true.
          CONTINUE.
        ENDIF.
        lo_stage->add( iv_path     = ls_li-file-path
                       iv_filename = ls_li-file-filename
                       iv_data     = ls_li-file-data ).
      ENDLOOP.
      " 本地删除：remote 文件还在、status 标记本地删除
      LOOP AT ls_files-remote INTO DATA(ls_rm).
        READ TABLE ls_files-status INTO ls_st
          WITH TABLE KEY path = ls_rm-path filename = ls_rm-filename.
        IF sy-subrc <> 0 OR ls_st-match = abap_true.
          CONTINUE.
        ENDIF.
        READ TABLE ls_files-local WITH KEY file-path = ls_rm-path
                                           file-filename = ls_rm-filename
                                           TRANSPORTING NO FIELDS.
        IF sy-subrc = 0.
          CONTINUE. " 已在上面 add
        ENDIF.
        lo_stage->rm( iv_path = ls_rm-path iv_filename = ls_rm-filename ).
      ENDLOOP.
      IF lo_stage->count( ) = 0.
        raise_sfa( iv_key = 'BRIDGE_BAD_REQUEST'
                   iv_msg = 'nothing to push: no changed files found' ).
      ENDIF.
    ELSE.
      " 显式清单：files=[{path, filename, action=add|rm|reset|ignore, data_b64?}]
      " add 无 data_b64 → 取本地内容
      DATA lt_names TYPE string_table.
      TRY.
          lt_names = ii_in->members( '/files' ).
        CATCH cx_root.
          lt_names = VALUE #( ).
      ENDTRY.
      IF lt_names IS INITIAL.
        raise_sfa( iv_key = 'BRIDGE_BAD_REQUEST' iv_msg = 'push files list is empty' ).
      ENDIF.
      LOOP AT lt_names INTO DATA(lv_entry).
        DATA(lv_base) = |/files/{ lv_entry }|.
        DATA(lv_fpath) = js_str( ii_in = ii_in iv_path = |{ lv_base }/path| ).
        DATA(lv_fname) = js_str( ii_in = ii_in iv_path = |{ lv_base }/filename| ).
        DATA(lv_action) = js_str( ii_in = ii_in iv_path = |{ lv_base }/action| ).
        IF lv_action IS INITIAL.
          lv_action = 'add'.
        ENDIF.
        CASE lv_action.
          WHEN 'add'.
            DATA lv_b64 TYPE string.
            lv_b64 = js_str( ii_in = ii_in iv_path = |{ lv_base }/data_b64| ).
            IF lv_b64 IS INITIAL.
              " 从本地工作区取（对象刚在 SAP 侧改过的常规流）
              DATA(lt_local) = lo_repo->get_files_local( ).
              READ TABLE lt_local INTO DATA(ls_local)
                WITH KEY file-path = lv_fpath file-filename = lv_fname.
              IF sy-subrc <> 0.
                raise_sfa( iv_key = 'BRIDGE_BAD_REQUEST'
                           iv_msg = |file { lv_fpath }{ lv_fname } not found locally| ).
              ENDIF.
              lo_stage->add( iv_path = lv_fpath iv_filename = lv_fname
                             iv_data = ls_local-file-data ).
            ELSE.
              lo_stage->add( iv_path = lv_fpath iv_filename = lv_fname
                             iv_data = str_to_xstr( lv_b64 ) ).
            ENDIF.
          WHEN 'rm'.
            lo_stage->rm( iv_path = lv_fpath iv_filename = lv_fname ).
          WHEN 'reset'.
            lo_stage->reset( iv_path = lv_fpath iv_filename = lv_fname ).
          WHEN 'ignore'.
            lo_stage->ignore( iv_path = lv_fpath iv_filename = lv_fname ).
          WHEN OTHERS.
            raise_sfa( iv_key = 'BRIDGE_BAD_REQUEST'
                       iv_msg = |unknown stage action "{ lv_action }"| ).
        ENDCASE.
      ENDLOOP.
    ENDIF.

    " ---- 内容级冲突防护（2026-12-08 实证驱动）----
    " init() 使 push 的 parent 总是真实远端头（合法 fast-forward，永不 force），
    " git 层拒绝几乎不可达 → 残余风险是静默覆盖：要提交的文件在上次同步后被
    " 远端改过（rstate 非空）时，本地内容会顶掉远端编辑。GUI 在 stage 屏有
    " 警示，API 没有 → 这里拒绝（409），先 pull 对齐再推。
    LOOP AT lo_stage->get_all( ) INTO DATA(ls_g).
      " 只看会覆盖远端内容的动作；reset/ignore 不进提交
      IF ls_g-method NA 'AR'.
        CONTINUE.
      ENDIF.
      READ TABLE ls_files-status INTO DATA(ls_gs)
        WITH TABLE KEY path = ls_g-file-path filename = ls_g-file-filename.
      IF sy-subrc = 0 AND ls_gs-rstate IS NOT INITIAL
         AND NOT ( ls_g-method = 'R' AND ls_gs-rstate = 'D' ).
        raise_sfa( iv_key = 'PUSH_CONFLICT'
                   iv_msg = |file { ls_g-file-filename } changed on remote since last sync (rstate={ ls_gs-rstate }); pull first, then push| ).
      ENDIF.
    ENDLOOP.

    " ---- push（本构建 push 直在 zif_abapgit_repo_online 上，无 factory 包装）----
    TRY.
        lo_online->push( is_comment = ls_comment io_stage = lo_stage ).
      CATCH zcx_abapgit_exception INTO DATA(lx_push).
        " 非快进/远端领先 → 服务端 ng（cannot lock ref…but expected /
        " failed to update ref）→ 类型化 PUSH_CONFLICT
        DATA(lv_ptext) = lx_push->get_text( ).
        IF lv_ptext CP '*cannot lock ref*' OR lv_ptext CP '*failed to update ref*'
            OR lv_ptext CP '*fetch first*' OR lv_ptext CP '*non-fast*'
            OR lv_ptext CP '*stale info*'.
          raise_sfa( iv_key = 'PUSH_CONFLICT' iv_msg = lv_ptext ).
        ELSE.
          RAISE EXCEPTION lx_push.
        ENDIF.
    ENDTRY.

    DATA(lo_out) = out_new( ).
    lo_out->set( iv_path = '/ok' iv_val = abap_true ).
    lo_out->set( iv_path = '/package' iv_val = lv_pkg ).
    lo_out->set( iv_path = '/url' iv_val = lo_online->get_url( ) ).
    lo_out->set( iv_path = '/branch' iv_val = lo_online->get_selected_branch( ) ).
    lo_out->set( iv_path = '/staged' iv_val = lo_stage->count( ) ).
    rv_out = lo_out->stringify( ).

  ENDMETHOD.


  METHOD escape_json.

    " JSON 字符串字面量转义（信封 message/class 字段用；ajson 只在
    " 结果主体上使用，信封是手工拼接的最小路径）
    rv_json = iv_text.
    REPLACE ALL OCCURRENCES OF '\' IN rv_json WITH '\\'.
    REPLACE ALL OCCURRENCES OF '"' IN rv_json WITH '\"'.
    REPLACE ALL OCCURRENCES OF cl_abap_char_utilities=>newline IN rv_json WITH '\n'.
    REPLACE ALL OCCURRENCES OF cl_abap_char_utilities=>cr_lf IN rv_json WITH '\n'.
    REPLACE ALL OCCURRENCES OF cl_abap_char_utilities=>horizontal_tab IN rv_json
      WITH '\t'.
    rv_json = '"' && rv_json && '"'.

  ENDMETHOD.


ENDCLASS.
