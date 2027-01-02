import type { AllowedHosts } from "../api/types.ts";

export const networkModes = ["all", "allowlist", "none"] as const;
export type NetworkMode = (typeof networkModes)[number];

/** The hosts that the common package managers install from. */
export const packageRegistries = [
  "registry.npmjs.org",
  "registry.yarnpkg.com",
  "pypi.org",
  "files.pythonhosted.org",
  "crates.io",
  "index.crates.io",
  "static.crates.io",
  "proxy.golang.org",
  "sum.golang.org",
  "repo.maven.apache.org",
  "rubygems.org",
  "index.rubygems.org",
];

export const modeOf = ({ allow_all, hosts }: AllowedHosts): NetworkMode => {
  return allow_all ? "all" : hosts.length > 0 ? "allowlist" : "none";
};
/** One host per line, each of them once and in lower case as the server keeps it. */
export const parseHosts = (text: string): string[] => {
  const hosts = text.split("\n").map((line) => line.trim().toLowerCase());
  return [...new Set(hosts.filter(Boolean))];
};
/** A host name, or `*.` before one; never a scheme, port or path. */
export const isHost = (entry: string): boolean => {
  const name = entry.replace(/^\*\./, "");
  return (
    name.length <= 253 &&
    name
      .split(".")
      .every((label) => /^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$/i.test(label))
  );
};
export const networkOf = (mode: NetworkMode, text: string): AllowedHosts => {
  return {
    allow_all: mode === "all",
    hosts: mode === "allowlist" ? parseHosts(text) : [],
  };
};
export const sameNetwork = (
  left: AllowedHosts,
  right: AllowedHosts,
): boolean => {
  return (
    left.allow_all === right.allow_all &&
    left.hosts.join("\n") === right.hosts.join("\n")
  );
};
