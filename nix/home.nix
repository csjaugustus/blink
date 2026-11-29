{ self, ... }:
{
  flake.homeModules.blink =
    {
      config,
      lib,
      pkgs,
      ...
    }:
    let
      cfg = config.services.blink;
    in
    {
      imports = [ (import ./_blink-common.nix { inherit self; }) ];

      config = lib.mkIf cfg.enable {
        assertions = [
          (lib.hm.assertions.assertPlatform "services.blink" pkgs lib.platforms.darwin)
          {
            assertion = cfg.config == null || cfg.luaConfig.enable;
            message = "services.blink.config (init.lua) requires services.blink.luaConfig.enable = true.";
          }
        ];
        home.packages = [ cfg.finalPackage ];
        launchd.agents.blink = {
          enable = true;
          config = {
            Label = "com.github.csjaugustus.blink";
            # The Mach service clients look up. launchd creates and holds the
            # port, so `blink send-cmd`/`query`/`subscribe` and the Lua module
            # keep working across a daemon restart rather than racing it to
            # register the name.
            MachServices = {
              "com.github.csjaugustus.blink" = true;
            };
            KeepAlive = {
              Crashed = true;
              SuccessfulExit = false;
            };
            Nice = -20;
            ProcessType = "Interactive";
            EnvironmentVariables = {
              NO_COLOR = "1";
              XDG_CONFIG_HOME =
                if config.xdg.enable then config.xdg.configHome else "${config.home.homeDirectory}/.config";
            };
            RunAtLoad = true;
            StandardOutPath = "/tmp/blink.log";
            StandardErrorPath = "/tmp/blink.err.log";
            Program = lib.getExe cfg.finalPackage;
          };
        };

        # TOML config (blink.toml). The blink.setup{...} in `config` (init.lua)
        # takes precedence over the options declared here.
        xdg.configFile."blink/blink.toml" = lib.mkIf (config.xdg.enable && cfg.settings != null) {
          source = cfg.settingsFile;
        };
        home.file.".blink.toml" = lib.mkIf (!config.xdg.enable && cfg.settings != null) {
          source = cfg.settingsFile;
        };

        # Lua config (init.lua), following blink's discovery order:
        # $XDG_CONFIG_HOME/blink/init.lua, else ~/.blink.lua.
        xdg.configFile."blink/init.lua" = lib.mkIf (config.xdg.enable && cfg.config != null) {
          source = cfg.configFile;
        };
        home.file.".blink.lua" = lib.mkIf (!config.xdg.enable && cfg.config != null) {
          source = cfg.configFile;
        };
      };
    };
}
