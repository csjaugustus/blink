{ self, ... }:
{
  flake.homeModules.fih =
    {
      config,
      lib,
      pkgs,
      ...
    }:
    let
      cfg = config.services.fih;
    in
    {
      imports = [ (import ./_fih-common.nix { inherit self; }) ];

      config = lib.mkIf cfg.enable {
        assertions = [
          (lib.hm.assertions.assertPlatform "services.fih" pkgs lib.platforms.darwin)
          {
            assertion = cfg.config == null || cfg.luaConfig.enable;
            message = "services.fih.config (init.lua) requires services.fih.luaConfig.enable = true.";
          }
        ];
        home.packages = [ cfg.finalPackage ];
        launchd.agents.fih = {
          enable = true;
          config = {
            Label = "com.github.csjaugustus.fih";
            # The Mach service clients look up. launchd creates and holds the
            # port, so `fih send-cmd`/`query`/`subscribe` and the Lua module
            # keep working across a daemon restart rather than racing it to
            # register the name.
            MachServices = {
              "com.github.csjaugustus.fih" = true;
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
            StandardOutPath = "/tmp/fih.log";
            StandardErrorPath = "/tmp/fih.err.log";
            Program = lib.getExe cfg.finalPackage;
          };
        };

        # TOML config (fih.toml). The fih.setup{...} in `config` (init.lua)
        # takes precedence over the options declared here.
        xdg.configFile."fih/fih.toml" = lib.mkIf (config.xdg.enable && cfg.settings != null) {
          source = cfg.settingsFile;
        };
        home.file.".fih.toml" = lib.mkIf (!config.xdg.enable && cfg.settings != null) {
          source = cfg.settingsFile;
        };

        # Lua config (init.lua), following fih's discovery order:
        # $XDG_CONFIG_HOME/fih/init.lua, else ~/.fih.lua.
        xdg.configFile."fih/init.lua" = lib.mkIf (config.xdg.enable && cfg.config != null) {
          source = cfg.configFile;
        };
        home.file.".fih.lua" = lib.mkIf (!config.xdg.enable && cfg.config != null) {
          source = cfg.configFile;
        };
      };
    };
}
