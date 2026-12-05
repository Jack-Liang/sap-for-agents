CLASS zcl_sobj_demo DEFINITION PUBLIC FINAL CREATE PUBLIC.
  PUBLIC SECTION.
    CONSTANTS c_greeting TYPE string VALUE `hello from sobj`.
    METHODS greet
      IMPORTING iv_name TYPE string
      RETURNING VALUE(rv_text) TYPE string.
ENDCLASS.



CLASS zcl_sobj_demo IMPLEMENTATION.
  METHOD greet.
    rv_text = |{ c_greeting }, { iv_name }!|.
  ENDMETHOD.
ENDCLASS.
