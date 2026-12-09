# Build the NixOS modules for every *.nix under operatorDir.
# Each fragment may be a plain attrset or a function that takes `params`
# (and the usual module args). Definitions keep `_file` on the fragment path
# so the guard can name the file that set a reserved option.
{ lib, operatorDir }:
let
  names =
    if !(builtins.pathExists operatorDir) then
      [ ]
    else
      builtins.sort builtins.lessThan (
        builtins.filter (lib.hasSuffix ".nix") (builtins.attrNames (builtins.readDir operatorDir))
      );

  # True when the fragment source names the `disabledModules` identifier.
  # That option removes modules before definition locations exist, so the
  # guard cannot see it; refuse the fragment instead.
  hasDisabledModules =
    text:
    let
      padded = " ${text} ";
    in
    builtins.match ".*[^A-Za-z0-9_]disabledModules[^A-Za-z0-9_].*" padded != null;

  operatorModule =
    name:
    let
      file = operatorDir + "/${name}";
      fileStr = toString file;
      json = operatorDir + "/${lib.removeSuffix ".nix" name}.json";
      params = if builtins.pathExists json then builtins.fromJSON (builtins.readFile json) else { };
      text = builtins.readFile file;
    in
    if hasDisabledModules text then
      {
        _file = fileStr;
        config.assertions = [
          {
            assertion = false;
            message = "operator.d/${name} must not set disabledModules; remove that from the fragment";
          }
        ];
      }
    else
      let
        fragment = import file;
      in
      {
        _file = fileStr;
        imports = [
          (
            if builtins.isFunction fragment then
              lib.setFunctionArgs (args: fragment (args // { inherit params; })) (
                removeAttrs (lib.functionArgs fragment) [ "params" ]
              )
            else
              fragment
          )
        ];
      };
in
map operatorModule names
