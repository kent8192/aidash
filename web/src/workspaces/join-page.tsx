import { FolderLock } from "lucide-react";
import { MainColumn, ScreenHeader, StateBadge } from "../components/patterns";
import { useCopy } from "../ui";
import { useWorkspace } from "./context";
import { workspaceCopy } from "./copy";
import { JoinForm } from "./join-form";

/** What an administrator finds at every address of such a Workspace. */
export const JoinPage = () => {
  const copy = useCopy(workspaceCopy);
  const { workspace } = useWorkspace();
  return (
    <>
      <ScreenHeader
        title={workspace.label}
        status={<StateBadge tone="neutral">{copy.restricted}</StateBadge>}
      />
      <MainColumn>
        <section className="grid max-w-[64ch] gap-4 py-4">
          <FolderLock aria-hidden className="size-6 text-muted-foreground" />
          <h2 className="text-base font-semibold">{copy.joinTitle}</h2>
          <JoinForm />
        </section>
      </MainColumn>
    </>
  );
};
