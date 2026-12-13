# Fail evaluation when a file under operator.d defines a reserved option.
# Also declares kcore.operator.outputs for fragments that report values back.
{ operatorDir }:
{
  lib,
  options,
  ...
}:
let
  reserved = import ./operator-reserved.nix;
  operatorPrefix = toString operatorDir;

  isOperatorFile =
    file:
    let
      s = toString file;
    in
    lib.hasPrefix operatorPrefix s;

  # Walk an options attrset and collect every Option value with its path.
  walkOptions =
    path: value:
    if lib.isOption value then
      [
        {
          inherit path;
          option = value;
        }
      ]
    else if builtins.isAttrs value then
      lib.concatLists (lib.mapAttrsToList (name: child: walkOptions (path ++ [ name ]) child) value)
    else
      [ ];

  atPath =
    path: attrs:
    lib.foldl' (
      cur: name: if cur == null || !(builtins.isAttrs cur) || !(cur ? ${name}) then null else cur.${name}
    ) attrs path;

  pathStr = path: lib.concatStringsSep "." (map toString path);

  # Definitions of `opt` that came from operator.d.
  operatorDefs =
    opt:
    if !(opt ? definitionsWithLocations) then
      [ ]
    else
      builtins.filter (d: isOperatorFile d.file) opt.definitionsWithLocations;

  # Assertions for one option that must not be set from operator.d.
  checkOption =
    path: opt:
    map (d: {
      assertion = false;
      message = "operator.d fragment ${toString d.file} must not set ${pathStr path}";
    }) (operatorDefs opt);

  # Assertions for every leaf under a reserved tree.
  checkTree =
    path:
    let
      root = atPath path options;
    in
    if root == null then
      [ ]
    else
      lib.concatMap (entry: checkOption entry.path entry.option) (walkOptions path root);

  # kcore.* except kcore.operator.
  checkKcore =
    let
      root = options.kcore or null;
    in
    if root == null || !(builtins.isAttrs root) then
      [ ]
    else
      lib.concatLists (
        lib.mapAttrsToList (
          name: child:
          if name == "operator" then
            [ ]
          else
            lib.concatMap (entry: checkOption entry.path entry.option) (walkOptions [ "kcore" name ] child)
        ) root
      );

  # systemd.services."kcore-*" contributed by operator.d.
  checkSystemdServices =
    let
      opt = options.systemd.services or null;
      defs = if opt == null || !(opt ? definitionsWithLocations) then [ ] else operatorDefs opt;
      prefix = reserved.systemdServicePrefix;
    in
    lib.concatMap (
      d:
      let
        names =
          if builtins.isAttrs d.value then
            builtins.filter (lib.hasPrefix prefix) (builtins.attrNames d.value)
          else
            [ ];
      in
      map (name: {
        assertion = false;
        message = "operator.d fragment ${toString d.file} must not set systemd.services.\"${name}\"";
      }) names
    ) defs;

  # attrsOf keys such as networking.interfaces.br0 / networking.bridges.br0 /
  # fileSystems."/" when the parent option is attrsOf.
  checkAttrsKey =
    path: key:
    let
      parentPath = lib.init path;
      opt = atPath parentPath options;
      defs = if opt == null || !(lib.isOption opt) then [ ] else operatorDefs opt;
    in
    lib.concatMap (
      d:
      lib.optional (builtins.isAttrs d.value && d.value ? ${key}) {
        assertion = false;
        message = "operator.d fragment ${toString d.file} must not set ${pathStr path}";
      }
    ) defs;

  # Prefer leaf option checks; fall back to attrsOf key checks for paths like
  # fileSystems."/" that are attrsOf submodule entries.
  checkSingle =
    path:
    let
      opt = atPath path options;
    in
    if opt != null && lib.isOption opt then
      checkOption path opt
    else
      checkAttrsKey path (lib.last path);

  treeAssertions = lib.concatMap checkTree reserved.trees;
  optionAssertions = lib.concatMap checkSingle reserved.options;
in
{
  options.kcore.operator.outputs = lib.mkOption {
    type = lib.types.attrsOf lib.types.str;
    default = { };
    description = ''
      String values a NixConfig fragment reports back to the controller.
      Fragments may set this; every other kcore.* option is reserved.
    '';
  };

  config.assertions = treeAssertions ++ checkKcore ++ optionAssertions ++ checkSystemdServices;
}
