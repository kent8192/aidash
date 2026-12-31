import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { api } from "../api/client";
import { messageOf } from "../api/errors";
import { queries } from "../api/queries";
import type { WorkspaceFile } from "../api/types";
import { uploadFile, whenRateAllows } from "../uploads";
import { useWorkspace } from "../workspaces/context";
import { pathIn } from "./model";

export type Upload = {
  name: string;
  size: number;
  sent: number;
  stored: boolean;
  error: string | null;
};

/**
 * Sends files into the open Workspace one after another. A file that fails
 * does not hold up the others; choosing it again resumes where it stopped.
 * A path that is taken gets a new version of its file.
 */
export const useUpload = (onStored?: (files: WorkspaceFile[]) => void) => {
  const client = useQueryClient();
  const { workspace, identity } = useWorkspace();
  const [uploads, setUploads] = useState<Upload[]>([]);
  const change = (index: number, patch: Partial<Upload>) =>
    setUploads((known) =>
      known.map((upload, at) =>
        at === index ? { ...upload, ...patch } : upload,
      ),
    );
  const send = useMutation({
    mutationFn: async ({
      files,
      folder,
    }: {
      files: File[];
      folder: string;
    }) => {
      setUploads(
        files.map(({ name, size }) => ({
          name,
          size,
          sent: 0,
          stored: false,
          error: null,
        })),
      );
      const known = await api.files.list(workspace.id);
      const stored: WorkspaceFile[] = [];
      for (const [index, file] of files.entries()) {
        try {
          const upload_id = await uploadFile(
            { workspace: workspace.id, identity },
            file,
            (sent) => change(index, { sent }),
          );
          const path = pathIn(folder, file.name);
          const replaced = known.find((entry) => entry.path === path);
          stored.push(
            await whenRateAllows(() =>
              api.files.create(workspace.id, {
                upload_id,
                path,
                ...(replaced && { expected_version: replaced.version }),
              }),
            ),
          );
          change(index, { sent: file.size, stored: true });
        } catch (error) {
          change(index, { error: messageOf(error) });
        }
      }
      return stored;
    },
    onError: (error) =>
      setUploads((known) =>
        known.map((upload) => ({ ...upload, error: messageOf(error) })),
      ),
    onSuccess: async (stored) => {
      await client.invalidateQueries(queries.files(workspace.id));
      onStored?.(stored);
    },
  });
  return { uploads, sending: send.isPending, send: send.mutate };
};
