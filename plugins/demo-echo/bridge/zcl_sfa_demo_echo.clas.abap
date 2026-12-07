CLASS zcl_sfa_demo_echo DEFINITION PUBLIC FINAL CREATE PUBLIC.
  PUBLIC SECTION.
    CONSTANTS c_bridge_version TYPE string VALUE `0.1.0`.

    "! 桥分发入口（thin-plugin ABI：IV_OP/IV_PAYLOAD → EV_RESULT/EV_CODE）。
    "! 本示例刻意保持零依赖（无 ajson）——JSON 用最小手工拼接 +
    "! escape_json 转义，演示"最小编译面"也能过 ABI。
    CLASS-METHODS dispatch
      IMPORTING iv_op      TYPE string
                iv_payload TYPE string OPTIONAL
      EXPORTING ev_result  TYPE string
                ev_code    TYPE i.

    "! JSON 字符串字面量转义（信封用；与内置桥同款最小实现）
    CLASS-METHODS escape_json IMPORTING iv_text        TYPE string
                              RETURNING VALUE(rv_text) TYPE string.
  PROTECTED SECTION.
  PRIVATE SECTION.
    CLASS-METHODS op_bridge_info RETURNING VALUE(rv_out) TYPE string.
    CLASS-METHODS op_echo IMPORTING iv_payload      TYPE string
                          RETURNING VALUE(rv_out)   TYPE string
                          RAISING   cx_static_check.
    CLASS-METHODS op_sysinfo RETURNING VALUE(rv_out) TYPE string.
ENDCLASS.

CLASS zcl_sfa_demo_echo IMPLEMENTATION.

  METHOD dispatch.

    CLEAR: ev_result, ev_code.

    TRY.
        CASE iv_op.
          WHEN 'bridge_info'.
            ev_result = op_bridge_info( ).
            ev_code = 0.
          WHEN 'echo'.
            ev_result = op_echo( iv_payload ).
            ev_code = 0.
          WHEN 'sysinfo'.
            ev_result = op_sysinfo( ).
            ev_code = 0.
          WHEN OTHERS.
            " 类型化错误信封（SFAERR|KEY|MSG 前缀约定——网关 envelope 映射）
            ev_code = 5.
            ev_result = '{"ok":false,"error":"BRIDGE_BAD_REQUEST","message":'
              && escape_json( |unknown op "{ iv_op }"| ) && '}'.
        ENDCASE.
      CATCH cx_root INTO DATA(lx).
        " 上游原文透传，绝不吞（BRIDGE_ERROR 契约）
        ev_code = 1.
        ev_result = '{"ok":false,"error":"BRIDGE_ERROR","message":'
          && escape_json( lx->get_text( ) ) && '}'.
    ENDTRY.

  ENDMETHOD.


  METHOD escape_json.

    rv_text = iv_text.
    REPLACE ALL OCCURRENCES OF '\' IN rv_text WITH '\\'.
    REPLACE ALL OCCURRENCES OF '"' IN rv_text WITH '\"'.
    REPLACE ALL OCCURRENCES OF cl_abap_char_utilities=>newline IN rv_text WITH '\n'.
    REPLACE ALL OCCURRENCES OF cl_abap_char_utilities=>cr_lf(1) IN rv_text WITH '\r'.
    REPLACE ALL OCCURRENCES OF cl_abap_char_utilities=>horizontal_tab IN rv_text WITH '\t'.

  ENDMETHOD.


  METHOD op_bridge_info.

    rv_out = '{"ok":true,"bridge_version":"' && c_bridge_version
      && '","plugin":"demo-echo","sysid":"' && escape_json( |{ sy-sysid }| )
      && '"}'.

  ENDMETHOD.


  METHOD op_echo.

    " 验线协议：payload 原样回传（object 形态包一层；空 payload 也合法）
    rv_out = '{"ok":true,"echo":'
      && COND string( WHEN iv_payload IS INITIAL THEN 'null'
                      ELSE iv_payload )
      && '}'.

  ENDMETHOD.


  METHOD op_sysinfo.

    " 演示多类型导出：字符串 + 整数 + 时间戳（ISO）
    rv_out = '{"ok":true,"sysid":"' && escape_json( |{ sy-sysid }| )
      && '","client":"' && |{ sy-mandt }|
      && '","user":"' && escape_json( |{ sy-uname }| )
      && '","login_lang":"' && escape_json( |{ sy-langu }| )
      && '","date_iso":"' && |{ sy-datum DATE = ISO }|
      && '","code_page":' && |{ sy-cpage }|
      && '}'.

  ENDMETHOD.

ENDCLASS.
