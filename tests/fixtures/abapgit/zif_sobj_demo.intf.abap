INTERFACE zif_sobj_demo PUBLIC.
  CONSTANTS c_version TYPE string VALUE `1.0.0`.
  METHODS hello
    IMPORTING iv_who TYPE string
    RETURNING VALUE(rv_msg) TYPE string.
ENDINTERFACE.
