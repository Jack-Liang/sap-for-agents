FUNCTION z_sfa_demo_echo.
*"----------------------------------------------------------------------
*"*"本地接口：
*"  IMPORTING
*"     VALUE(IV_OP) TYPE STRING
*"     VALUE(IV_PAYLOAD) TYPE STRING OPTIONAL
*"  EXPORTING
*"     VALUE(EV_RESULT) TYPE STRING
*"     VALUE(EV_CODE) TYPE INT4
*"----------------------------------------------------------------------

  " sap-for-agents demo thin-plugin 桥入口（thin-plugin ABI 参考实现）：
  " 全部逻辑在桥类（ZCL_SFA_DEMO_ECHO）——FM 只是转发薄壳。
  zcl_sfa_demo_echo=>dispatch(
    EXPORTING
      iv_op      = iv_op
      iv_payload = iv_payload
    IMPORTING
      ev_result  = ev_result
      ev_code    = ev_code ).

ENDFUNCTION.
