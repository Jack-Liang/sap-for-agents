FUNCTION z_sfa_bridge.
*"----------------------------------------------------------------------
*"*"本地接口：
*"  IMPORTING
*"     VALUE(IV_OP) TYPE STRING
*"     VALUE(IV_PAYLOAD) TYPE STRING OPTIONAL
*"  EXPORTING
*"     VALUE(EV_RESULT) TYPE STRING
*"     VALUE(EV_CODE) TYPE INT4
*"----------------------------------------------------------------------

  " sap-for-agents abapGit 桥的唯一对外入口：
  "   IV_OP      = 桥 op 名（bridge_info/serialize/import_files/pull/
  "                repo_list/repo_add/repo_status/repo_delete/push）
  "   IV_PAYLOAD = op 参数（JSON）
  "   EV_RESULT  = 结果（JSON；ok=false 时含 error/message 结构化信封）
  "   EV_CODE    = 0=ok；负语义见 ZCL_SFA_ABAPGIT_BRIDGE=>C_CODE
  " 全部逻辑在桥类（漂移隔离层——abapGit API 变更只动桥类一个文件）。
  zcl_sfa_abapgit_bridge=>dispatch(
    EXPORTING
      iv_op      = iv_op
      iv_payload = iv_payload
    IMPORTING
      ev_result  = ev_result
      ev_code    = ev_code ).

ENDFUNCTION.
