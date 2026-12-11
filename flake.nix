{
    inputs = {
        nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
        flake-utils.url = "github:numtide/flake-utils";
        rust-overlay = {
            url = "github:oxalica/rust-overlay";
            inputs.nixpkgs.follows = "nixpkgs";
        };
        crane.url = "github:ipetkov/crane";
    };

    outputs =
        {
            self,
            nixpkgs,
            flake-utils,
            rust-overlay,
            crane,
            ...
        }:
        flake-utils.lib.eachDefaultSystem (
            system:
            let
                pkgs = nixpkgs.legacyPackages.${system};
                inherit (pkgs) lib;
                rust-bin = rust-overlay.lib.mkRustBin { } pkgs;
                rust' = rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;
                craneLib = (crane.mkLib pkgs).overrideToolchain (_: rust');
                stdenvSelector =
                    p: if p.stdenv.hostPlatform.isElf then p.stdenvAdapters.useMoldLinker p.stdenv else p.stdenv;
                modelOut = builtins.getEnv "POINTER_MODEL_OUT";
                pointerModel =
                    if modelOut == "" then
                        null
                    else
                        builtins.path {
                            path = modelOut;
                            name = "pointer-model";
                        };
                ortEnv = {
                    ORT_LIB_PATH = "${lib.getLib pkgs.onnxruntime}/lib";
                    ORT_PREFER_DYNAMIC_LINK = "1";
                    ORT_SKIP_DOWNLOAD = "1";
                };
                commonArgs = {
                    src = lib.cleanSourceWith {
                        src = lib.cleanSource ./.;
                        filter =
                            path: type:
                            lib.hasSuffix "pointer-model/template.json" path
                            || lib.hasSuffix "/about.json" path
                            || craneLib.filterCargoSources path type;
                        name = "source";
                    };
                    strictDeps = true;
                    cargoExtraArgs = "--locked";
                    buildInputs = [ pkgs.onnxruntime ];
                    nativeBuildInputs = [ pkgs.makeWrapper ];
                    stdenv = stdenvSelector;
                    env = ortEnv // lib.optionalAttrs (pointerModel != null) { POINTER_MODEL_OUT = "${pointerModel}"; };
                };
                cargoArtifacts = craneLib.buildDepsOnly commonArgs;
                modmail = craneLib.buildPackage (
                    commonArgs
                    // {
                        inherit cargoArtifacts;
                        postInstall = lib.optionalString (pointerModel != null) ''
                            mkdir -p $out/share/modmail
                            cp -r ${pointerModel} $out/share/modmail/pointer-model
                            wrapProgram $out/bin/modmail \
                                --set-default POINTER_MODEL_DIR $out/share/modmail/pointer-model
                        '';
                        meta.mainProgram = "modmail";
                    }
                );
            in
            {
                packages = {
                    default = self.packages.${system}.modmail;
                    inherit modmail;
                };
                devShells.default =
                    craneLib.devShell.override { mkShell = pkgs.mkShell.override { stdenv = stdenvSelector pkgs; }; }
                        {
                            packages = [
                                pkgs.onnxruntime
                                pkgs.python313
                            ];
                            env = ortEnv;
                        };
            }
        );
}
