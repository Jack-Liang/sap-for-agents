REPORT zsobj_demo_prog_tmp.
DATA lv TYPE string.
lv = |sobj demo prog at { sy-uzeit }|.
WRITE / lv.
