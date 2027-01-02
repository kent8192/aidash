// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

const known: Record<string, string> = {
  "google.com": "Google",
  "microsoft.com": "Microsoft",
  "apple.com": "Apple",
  "github.com": "GitHub",
  "yahoo.com": "Yahoo!",
  "facebook.com": "Facebook",
  "linkedin.com": "LinkedIn",
};
/** "saml.acme-corp" was called "acme-corp" by whoever set it up. */
const nameOf = (id: string): string => {
  if (known[id]) return known[id];
  const given = id.replace(/^(oidc|saml)\./, "").replaceAll(/[-_]+/g, " ");
  return given.charAt(0).toUpperCase() + given.slice(1);
};

/**
 * The ways to sign in with another service, each under a name that a person
 * knows. The protocol only stands beside names that would otherwise repeat.
 */
export const federatedWays = (
  providers: string[],
): { id: string; name: string }[] => {
  const ids = providers.filter((id) => id !== "password");
  const names = ids.map(nameOf);
  return ids.map((id, index) => {
    const name = names[index];
    const repeated = names.filter((other) => other === name).length > 1;
    return {
      id,
      name: repeated ? `${name} (${id.split(".")[0].toUpperCase()})` : name,
    };
  });
};
