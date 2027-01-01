{
  description = "Hyprland session/power state machine: lid, monitors, profiles, GPU selection, powerd";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
      cargoToml = builtins.fromTOML (builtins.readFile ./Cargo.toml);
      hyprstate =
        {
          lib,
          rustPlatform,
          coreutils,
          runtimeShell,
          writeCBin,
        }:
        let
          sleepTestHelper = writeCBin "sleep-test-helper" ''
            #include <unistd.h>

            int main(void) {
              sleep(30);
              return 0;
            }
          '';
        in
        rustPlatform.buildRustPackage {
          pname = "hyprstate";
          inherit (cargoToml.package) version;

          src = lib.fileset.toSource {
            root = ./.;
            fileset = lib.fileset.unions [
              ./Cargo.toml
              ./Cargo.lock
              ./src
              ./crates
              ./tests
              ./dist
              ./README.md
              ./LICENSE
            ];
          };

          cargoLock = {
            lockFile = ./Cargo.lock;
            outputHashes = {
              "monitor-profiles-0.1.0" = "sha256-EhqvU/niEm9An0wz028Po6aGHHaz/9myupKiWKzI1H4=";
              "span-lines-0.1.0" = "sha256-yBAHDL1xoTBn/UAjhnewbccMx9jyE2N282ryGq7drFI=";
            };
          };

          postPatch = ''
            substituteInPlace src/sysio/procs.rs \
              --replace-fail /bin/sleep ${sleepTestHelper}/bin/sleep-test-helper
          '';

          postInstall = ''
            install -Dm644 dist/hyprstate.service $out/lib/systemd/user/hyprstate.service
            install -Dm644 dist/hyprstate-powerd.service $out/lib/systemd/system/hyprstate-powerd.service
            install -Dm644 dist/org.hyprstate.Power1.conf $out/share/dbus-1/system.d/org.hyprstate.Power1.conf
            install -Dm644 dist/org.hyprstate.Power1.service $out/share/dbus-1/system-services/org.hyprstate.Power1.service
            install -Dm644 dist/60-hyprstate-usb-wake.rules $out/lib/udev/rules.d/60-hyprstate-usb-wake.rules
            install -Dm755 dist/sleep-hook-wrapper.sh $out/lib/systemd/system-sleep/hyprstate
            install -Dm644 dist/90-hyprstate.system.preset $out/lib/systemd/system-preset/90-hyprstate.preset
            install -Dm644 dist/90-hyprstate.user.preset $out/lib/systemd/user-preset/90-hyprstate.preset
            install -Dm644 LICENSE $out/share/licenses/hyprstate/LICENSE
            install -Dm644 README.md $out/share/doc/hyprstate/README.md

            substituteInPlace $out/lib/systemd/user/hyprstate.service \
              --replace-fail /usr/bin/hyprstate $out/bin/hyprstate
            substituteInPlace $out/lib/systemd/system/hyprstate-powerd.service \
              --replace-fail /usr/bin/hyprstate $out/bin/hyprstate
            substituteInPlace $out/lib/systemd/system-sleep/hyprstate \
              --replace-fail '#!/bin/bash' '#!${runtimeShell}' \
              --replace-fail /usr/bin/hyprstate $out/bin/hyprstate
            substituteInPlace $out/lib/udev/rules.d/60-hyprstate-usb-wake.rules \
              --replace-fail /bin/sh ${runtimeShell}
            substituteInPlace $out/share/dbus-1/system-services/org.hyprstate.Power1.service \
              --replace-fail /bin/false ${coreutils}/bin/false
          '';

          meta = {
            inherit (cargoToml.package) description;
            homepage = "https://github.com/MasonRhodesDev/hyprstate";
            license = lib.licenses.mit;
            mainProgram = "hyprstate";
            platforms = lib.platforms.linux;
          };
        };
    in
    {
      overlays.default = final: _prev: {
        hyprstate = final.callPackage hyprstate { };
      };

      packages = forAllSystems (pkgs: {
        hyprstate = pkgs.callPackage hyprstate { };
        default = self.packages.${pkgs.stdenv.hostPlatform.system}.hyprstate;
      });

      checks = forAllSystems (pkgs: {
        hyprstate = self.packages.${pkgs.stdenv.hostPlatform.system}.hyprstate;
      });

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          inputsFrom = [ self.packages.${pkgs.stdenv.hostPlatform.system}.hyprstate ];
          packages = [
            pkgs.cargo-deny
            pkgs.clippy
            pkgs.rustfmt
            pkgs.rust-analyzer
          ];
        };
      });

      formatter = forAllSystems (pkgs: pkgs.nixfmt);
    };
}
