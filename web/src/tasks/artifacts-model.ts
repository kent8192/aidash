import type { Artifact, ArtifactRef } from "../api/types.ts";
import { resolveRelativeFilePath } from "../file-preview/relative-path.ts";

export const refOf = (artifact: Artifact): ArtifactRef => {
  return { artifact_id: artifact.id, version: artifact.version };
};
export const isVersion = (artifact: Artifact, ref: ArtifactRef): boolean => {
  return artifact.id === ref.artifact_id && artifact.version === ref.version;
};
export type ArtifactGroup = {
  id: string;
  /** Newest first; every version stays what it was when it was published. */
  versions: Artifact[];
};
/** One entry per Artifact, the most recently published at the top. */
export const groupArtifacts = (artifacts: Artifact[]): ArtifactGroup[] => {
  const groups = new Map<string, Artifact[]>();
  for (const artifact of artifacts)
    groups.set(artifact.id, [...(groups.get(artifact.id) ?? []), artifact]);
  return [...groups]
    .map(([id, versions]) => ({
      id,
      versions: versions.sort((left, right) => right.version - left.version),
    }))
    .sort((left, right) =>
      right.versions[0].created_at.localeCompare(left.versions[0].created_at),
    );
};
/**
 * What a relative image in a Markdown Artifact points at: the newest version
 * its author had published under that name by then. A later version would show
 * something the author never saw beside this text.
 */
export const siblingArtifact = (
  artifacts: Artifact[],
  from: Artifact,
  reference: string,
): Artifact | null => {
  const name = resolveRelativeFilePath(from.name, reference);
  if (name === null) return null;
  return (
    artifacts
      .filter(
        (artifact) =>
          artifact.name === name &&
          artifact.author_run_id === from.author_run_id &&
          artifact.created_at <= from.created_at,
      )
      .sort((left, right) =>
        right.created_at.localeCompare(left.created_at),
      )[0] ?? null
  );
};
