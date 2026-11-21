# Shared option schema and Lua-wrapping helpers for the fih Home Manager and
# nix-darwin modules, which otherwise duplicate this verbatim and differ only in
# their platform-specific `config` block.
#
# Underscore-prefixed so flake.nix's `imports = [ (import-tree ./nix) ]` skips
# it: this is a plain module fragment imported by home.nix / darwin.nix, not a
# flake-parts module. Applied as `import ./_fih-common.nix { inherit self; }`.
{ self }:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.services.fih;
  tomlFormat = pkgs.formats.toml { };

  luaPackages = cfg.lua.pkgs;
  resolvedExtraLuaPackages = if cfg.luaConfig.enable then cfg.extraLuaPackages luaPackages else [ ];
  luaPaths = lib.optional (resolvedExtraLuaPackages != [ ]) (
    lib.concatMapStringsSep ";" luaPackages.getLuaPath resolvedExtraLuaPackages
  );
  luaCPaths = lib.optional (resolvedExtraLuaPackages != [ ]) (
    lib.concatMapStringsSep ";" luaPackages.getLuaCPath resolvedExtraLuaPackages
  );
  makeWrapperArgs = lib.flatten (
    lib.filter (x: x != [ ]) [
      (lib.optional (cfg.extraPackages != [ ]) [
        "--prefix"
        "PATH"
        ":"
        "${lib.makeBinPath cfg.extraPackages}"
      ])

      (lib.optional (luaPaths != [ ]) [
        "--prefix"
        "LUA_PATH"
        ";"
        "${lib.concatStringsSep ";" luaPaths}"
      ])

      (lib.optional (luaCPaths != [ ]) [
        "--prefix"
        "LUA_CPATH"
        ";"
        "${lib.concatStringsSep ";" luaCPaths}"
      ])
    ]
  );
  wrapFih =
    package:
    pkgs.symlinkJoin {
      name = "fih-with-lua-wrapped";
      paths = [ package ];
      nativeBuildInputs = [ pkgs.makeWrapper ];
      passthru = package.passthru;
      postBuild = ''
        wrapProgram $out/bin/fih ${lib.escapeShellArgs makeWrapperArgs}
      '';
      inherit (cfg.package) meta;
    };
in
{
  options.services.fih = {
    enable = lib.mkEnableOption ''
      Install fih and configure the launchd agent.

      The first time this is enabled after installing/updating, macOS will prompt you
      to grant accessibilty permissions item in System Settings.

      After granting permissions you may have to manually restart the service:
      `launchctl start com.github.csjaugustus.fih`

      You can verify the service is running correctly from your terminal.
      Run: `launchctl list | grep fih`

      In case of failure, check the logs with `cat /tmp/fih.err.log`.
    '';

    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      description = "The fih package to use.";
    };

    extraPackages = lib.mkOption {
      type = with lib.types; listOf package;
      default = [ ];
      example = lib.literalExpression "[ pkgs.sketchybar ]";
      description = ''
        Extra packages to add to the PATH when fih is run. This is
        useful for adding dependencies that fih's Lua scripts may
        require, such as `sketchybar` for `require("sbar")`.
      '';
    };

    finalPackage = lib.mkOption {
      type = lib.types.package;
      readOnly = true;
      default =
        if cfg.luaConfig.enable then
          wrapFih (
            cfg.package.override {
              enableLua = true;
              lua = cfg.lua;
            }
          )
        else
          cfg.package.override { enableLua = false; };
      description = ''
        The final fih package that will be installed and run. This is
        the result of `package.override { enableLua = ...; lua = ...; }`
        (see `luaConfig.enable` and `lua`), so it may differ from
        `package` if those options are set.
      '';
    };

    lua = lib.mkOption {
      type = lib.types.package;
      default = cfg.package.luaModule.lua;
      defaultText = lib.literalExpression "config.services.fih.package.luaModule.lua";
      description = ''
        The Lua interpreter `extraLuaPackages` are resolved against.
        Defaults to whichever interpreter `services.fih.package`'s
        loadable Lua module was built for (see `fih.luaModule.override`
        in `nix/package.nix`), so overriding `package` alone keeps this in
        sync; override this directly if you need `extraLuaPackages` to
        resolve against a different interpreter than `package` was built
        with.
      '';
    };

    luaConfig = {
      enable = lib.mkOption {
        type = lib.types.bool;
        default = true;
        description = ''
          Whether `services.fih.package` is built with the embedded Lua
          scripting runtime (`init.lua`, `fih.on`/`fih.bind`,
          `fih.setup`) compiled in — the `lua` Cargo feature. Disable for
          a build with no Lua dependency at all. Only takes effect when
          `package` is left at its default (an overrideable `fih.override
          { enableLua = ...; }` derivation); implies `extraLuaPackages` and
          `config` are ignored when `false`.
        '';
      };
    };

    settings = lib.mkOption {
      type = lib.types.nullOr lib.types.attrs;
      default = null;
      description = ''
        fih configuration, rendered to a `fih.toml`. Ignored for the
        options a `config` (`init.lua`) `fih.setup{...}` call declares,
        which take precedence — see the fih configuration guide.
      '';
      example = {
        options = {
          focus_follows_mouse = true;
          mouse_follows_focus = true;
        };
        bindings = {
          window_focus_west = "cmd - h";
          window_focus_east = "cmd - l";
          window_resize = "alt - r";
          window_center = "alt - c";
          quit = "ctrl + alt - q";
        };
      };
    };

    config = lib.mkOption {
      type = with lib.types; nullOr (either lines path);
      default = null;
      example = ''
        fih.setup {
          options = { focus_follows_mouse = true },
          bindings = { ["window focus east"] = "alt - l" },
        }
      '';
      description = ''
        Contents of fih's `init.lua` — either a block of Lua source or a
        path to a file — written to `$XDG_CONFIG_HOME/fih/init.lua` (or
        `~/.fih.lua` when XDG is disabled). Mirrors Home Manager's
        `services.sketchybar.config`.

        Requires `luaConfig.enable = true`. When the script calls
        `fih.setup{...}` it becomes the authoritative configuration and the
        TOML `settings` are ignored; otherwise the two coexist (see the fih
        configuration guide). Unlike sketchybar's config it is not marked
        executable — fih loads it, it is not run as a shell script.
      '';
    };

    extraLuaPackages = lib.mkOption {
      type = with lib.types; functionTo (listOf package);
      default = _: [ ];
      defaultText = lib.literalExpression "luaPs: [ ]";
      example = lib.literalExpression "luaPs: [ (luaPs.callPackage ./sbarlua.nix { }) ]";
      description = ''
        Extra Lua packages made available to fih's embedded Lua runtime
        via `require(...)` (e.g. `require("sbar")` to call SketchyBar's
        Lua bridge directly from an `init.lua` `fih.on(...)` handler).
        This option accepts a function that takes a Lua package set and
        returns the packages to expose; it is deliberately the same shape
        as Home Manager's `programs.sketchybar.extraLuaPackages`, so the
        same package (e.g. `sbarlua`) can be passed to both options
        without duplicating the derivation.
      '';
    };

    # Computed, read-only: the generated config files the platform modules
    # write out (or reference via env vars), so neither has to repeat the
    # path-or-lines / TOML-generation logic.
    configFile = lib.mkOption {
      type = with lib.types; nullOr path;
      readOnly = true;
      default =
        if cfg.config == null then
          null
        else if lib.isPath cfg.config || lib.isStorePath cfg.config then
          cfg.config
        else
          pkgs.writeText "init.lua" cfg.config;
      description = "The generated `init.lua` file (from `config`), or `null`.";
    };

    settingsFile = lib.mkOption {
      type = with lib.types; nullOr path;
      readOnly = true;
      default = if cfg.settings == null then null else tomlFormat.generate "fih.toml" cfg.settings;
      description = "The generated `fih.toml` file (from `settings`), or `null`.";
    };
  };
}
