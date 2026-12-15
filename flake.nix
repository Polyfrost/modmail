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
                    stdenv = stdenvSelector;
                    env = ortEnv;
                };
                cargoArtifacts = craneLib.buildDepsOnly commonArgs;
                modmail = craneLib.buildPackage (
                    commonArgs
                    // {
                        inherit cargoArtifacts;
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
