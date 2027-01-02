import { Plus, Trash2 } from "lucide-react";
import { useState } from "react";
import { Button } from "./ui/button";

/** Rows of a form that a person adds, changes and removes. */
export const useRows = <T extends object>(first: () => T[]) => {
  const [rows, setRows] = useState(first);
  return {
    rows,
    add: (row: T) => setRows((known) => [...known, row]),
    change: (index: number, patch: Partial<T>) =>
      setRows((known) =>
        known.map((row, at) => (at === index ? { ...row, ...patch } : row)),
      ),
    remove: (index: number) =>
      setRows((known) => known.filter((_, at) => at !== index)),
  };
};

export const AddRow = ({ label, add }: { label: string; add: () => void }) => {
  return (
    <Button
      type="button"
      variant="outline"
      size="sm"
      className="w-fit"
      onClick={add}
    >
      <Plus aria-hidden />
      {label}
    </Button>
  );
};

export const RemoveRow = ({
  label,
  disabled,
  remove,
}: {
  label: string;
  disabled?: boolean;
  remove: () => void;
}) => {
  return (
    <Button
      type="button"
      variant="ghost"
      size="icon"
      aria-label={label}
      disabled={disabled}
      onClick={remove}
    >
      <Trash2 aria-hidden />
    </Button>
  );
};
