import { Link } from "@tanstack/react-router";
import { Check, ChevronDown, Lock, Plus, Users } from "lucide-react";
import { useState } from "react";
import type { Workspace } from "../api/types";
import {
  Popover,
  PopoverContent,
  PopoverTrigger,
} from "../components/ui/popover";
import { useCopy } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { CreateWorkspaceDialog } from "../workspaces/create-workspace";
import { orderWorkspaces } from "../workspaces/model";
import { shellCopy } from "./copy";
import { menuItem } from "./styles";

function WorkspaceIcon({ kind }: { kind: Workspace["kind"] }) {
  const Icon = kind === "personal" ? Lock : Users;
  return <Icon aria-hidden className="size-3.5 shrink-0" />;
}

/** Every Workspace this person can open; the address decides which one is. */
export function WorkspaceList({ onNavigate }: { onNavigate: () => void }) {
  const copy = useCopy(shellCopy);
  const { workspace, workspaces } = useWorkspace();
  const [creating, setCreating] = useState(false);
  return (
    <div className="grid gap-px">
      {orderWorkspaces(workspaces).map((entry) => (
        <Link
          key={entry.id}
          to="/w/$ws/tasks"
          params={{ ws: entry.id }}
          onClick={onNavigate}
          activeProps={{ "aria-current": undefined }}
          aria-current={entry.id === workspace.id ? "true" : undefined}
          className={menuItem}
        >
          <WorkspaceIcon kind={entry.kind} />
          <span className="min-w-0 flex-1 truncate">{entry.label}</span>
          <span className="shrink-0 text-[11px] text-faint">
            {entry.kind === "personal" ? copy.personal : copy.shared}
          </span>
          {entry.id === workspace.id && (
            <Check aria-hidden className="text-brand" />
          )}
        </Link>
      ))}
      <div className="my-1 border-t border-border" />
      <button
        type="button"
        className={menuItem}
        onClick={() => setCreating(true)}
      >
        <Plus aria-hidden />
        {copy.newWorkspace}
      </button>
      {creating && (
        <CreateWorkspaceDialog
          close={() => setCreating(false)}
          onCreated={onNavigate}
        />
      )}
    </div>
  );
}

export function WorkspaceSwitcher() {
  const copy = useCopy(shellCopy);
  const { workspace } = useWorkspace();
  const [open, setOpen] = useState(false);
  return (
    <Popover open={open} onOpenChange={setOpen}>
      <PopoverTrigger
        aria-label={copy.switchWorkspace(workspace.label)}
        className="inline-flex h-7 min-w-0 items-center gap-1.5 rounded-md px-2 text-muted-foreground transition-colors duration-150 hover:bg-surface hover:text-foreground aria-expanded:bg-surface aria-expanded:text-foreground"
      >
        <WorkspaceIcon kind={workspace.kind} />
        <span className="max-w-[32vw] truncate md:max-w-64">
          {workspace.label}
        </span>
        <ChevronDown aria-hidden className="size-3.5 shrink-0 text-faint" />
      </PopoverTrigger>
      <PopoverContent className="w-[min(320px,calc(100vw-1.5rem))] p-1.5">
        <WorkspaceList onNavigate={() => setOpen(false)} />
      </PopoverContent>
    </Popover>
  );
}
