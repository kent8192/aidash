import { useMutation, useQueryClient } from "@tanstack/react-query";
import { Trash2 } from "lucide-react";
import { useState, type ReactNode } from "react";
import { refreshRegistry, type RegistryKind } from "../api/queries";
import { ConfirmDialog } from "../components/form";
import { Button } from "../components/ui/button";
import { useTenant } from "../tenants/context";
import { useCopy } from "../ui";
import { registryCopy } from "./copy";

/** Takes something out of the Registry, once the person read what follows. */
export const RemoveButton = ({
  name,
  label,
  kinds,
  remove,
  children,
}: {
  name: string;
  /** What the confirmation is called, such as "Delete Agent". */
  label: string;
  /** The lists that change with it. */
  kinds: RegistryKind[];
  remove: () => Promise<void>;
  children: ReactNode;
}) => {
  const copy = useCopy(registryCopy);
  const client = useQueryClient();
  const { tenant } = useTenant();
  const [asking, setAsking] = useState(false);
  const removal = useMutation({
    mutationFn: remove,
    onSuccess: async () => {
      setAsking(false);
      await refreshRegistry(client, tenant.id, ...kinds);
    },
  });
  return (
    <>
      <Button
        type="button"
        variant="ghost"
        size="sm"
        aria-label={copy.removeNamed(name)}
        onClick={() => setAsking(true)}
      >
        <Trash2 aria-hidden />
        {copy.remove}
      </Button>
      {asking && (
        <ConfirmDialog
          title={copy.removeNamed(name)}
          label={label}
          pending={removal.isPending}
          error={removal.error}
          confirm={() => removal.mutate()}
          close={() => {
            removal.reset();
            setAsking(false);
          }}
        >
          {children}
        </ConfirmDialog>
      )}
    </>
  );
};

/** Opens the form of something in the Registry. */
export const EditButton = ({
  name,
  edit,
}: {
  name: string;
  edit: () => void;
}) => {
  const copy = useCopy(registryCopy);
  return (
    <Button
      type="button"
      variant="outline"
      size="sm"
      aria-label={copy.editNamed(name)}
      onClick={edit}
    >
      {copy.edit}
    </Button>
  );
};

/** What an administrator can do with the row that is open. */
export const Actions = ({ children }: { children: ReactNode }) => {
  return <div className="flex flex-wrap items-center gap-2">{children}</div>;
};
