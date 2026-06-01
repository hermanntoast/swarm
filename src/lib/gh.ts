// SPDX-License-Identifier: GPL-3.0-or-later
import { api } from "./ipc";
import type { Location, PrDetail, PrSummary } from "./types";

// A location-agnostic GitHub/PR surface, the sibling of `makeGitApi` (lib/git.ts).
// The PR panel drives a workspace's repo through one of these so the store never
// branches on local-vs-remote at every PR call site: the router closes over the
// workspace's `location` once and forwards each call to either the local `api.*`
// gh IPC or the host-addressed `api.remoteGithub` dispatch.
//
// SECURITY: the remote path is deliberately TOKENLESS here. The renderer never
// sees or sends the gh token — `api.remoteGithub(host, method, params)` carries
// only the repo path/number, and the Rust side injects the LOCAL machine's gh
// auth as `GH_TOKEN` over the encrypted RPC channel. So the same JS shape works
// for both locations, and the credential stays in Rust.
//
// The remote daemon runs the SAME `gh` ops the local commands run (it shells out
// to gh, not libgit2) and serializes the identical JSON shape, so casting
// `remoteGithub`'s `unknown` result to the local return type is sound.
export interface GhApi {
  prList(repoPath: string): Promise<PrSummary[]>;
  prDetail(repoPath: string, number: number): Promise<PrDetail | null>;
  prCheckout(repoPath: string, number: number): Promise<void>;
  ghLogin(): Promise<string | null>;
  ghAvailable(): Promise<boolean>;
}

// Build the gh surface for a workspace's location. Local repos route to the
// existing `api.*` gh commands unchanged. Remote repos route every op to the
// connected daemon via `api.remoteGithub(host, method, params)` — the `method`
// names and `params` keys here MUST match the daemon's gh method table exactly,
// and carry NO token (Rust adds it).
export function makeGhApi(location: Location): GhApi {
  if (location.kind === "remote") {
    const host = location.host;
    const call = <T>(method: string, params: Record<string, unknown>): Promise<T> =>
      api.remoteGithub(host, method, params) as Promise<T>;
    return {
      prList: (repoPath) => call<PrSummary[]>("pr_list", { repoPath }),
      prDetail: (repoPath, number) => call<PrDetail | null>("pr_detail", { repoPath, number }),
      prCheckout: (repoPath, number) => call<void>("pr_checkout", { repoPath, number }),
      ghLogin: () => call<string | null>("gh_login", {}),
      ghAvailable: () => call<boolean>("gh_available", {}),
    };
  }
  return {
    prList: (repoPath) => api.prList(repoPath),
    prDetail: (repoPath, number) => api.prDetail(repoPath, number),
    prCheckout: (repoPath, number) => api.prCheckout(repoPath, number),
    ghLogin: () => api.ghLogin(),
    ghAvailable: () => api.ghAvailable(),
  };
}
