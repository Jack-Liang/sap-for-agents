@AccessControl.authorizationCheck: #NOT_REQUIRED
@EndUserText.label: 'sample view for export fixtures'
define view entity ZSOBJ_DEMO_V as select from zsobj_demo
{
  key id,
  value
}
