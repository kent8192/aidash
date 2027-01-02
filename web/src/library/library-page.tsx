import { useNavigate, useSearch } from "@tanstack/react-router";
import { CollectionsSection } from "../collections/collections-section";
import { FilterTabs } from "../components/filter-tabs";
import { MainColumn, ScreenHeader } from "../components/patterns";
import { FilesSection } from "../files/files-section";
import { MemorySection } from "../memory/memory-section";
import { shellCopy } from "../shell/copy";
import { useCopy } from "../ui";
import { libraryCopy } from "./copy";
import { libraryKinds, type LibraryKind } from "./model";

const sections = {
  files: FilesSection,
  memory: MemorySection,
  collections: CollectionsSection,
} satisfies Record<LibraryKind, () => React.ReactNode>;

/** What the Workspace keeps for its Tasks: files, notes and Collections. */
export const LibraryPage = () => {
  const copy = useCopy(libraryCopy);
  const shell = useCopy(shellCopy);
  const { kind = "files" } = useSearch({ from: "/signed-in/w/$ws/library" });
  const navigate = useNavigate({ from: "/w/$ws/library" });
  const Shown = sections[kind];
  return (
    <>
      <ScreenHeader
        title={shell.library}
        actions={
          <FilterTabs
            label={copy.show}
            value={kind}
            options={libraryKinds.map((value) => ({
              value,
              label: copy.kinds[value],
            }))}
            onChange={(chosen) =>
              void navigate({
                search: (known) => ({ ...known, kind: chosen }),
                replace: true,
              })
            }
          />
        }
      />
      <MainColumn wide={kind === "files"}>
        <Shown />
      </MainColumn>
    </>
  );
};
