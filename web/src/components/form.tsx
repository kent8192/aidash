import type { UseQueryResult } from "@tanstack/react-query";
import { useState, type FormEvent, type ReactNode } from "react";
import { messageOf } from "../api/errors";
import { Field, Modal, useI18n } from "../ui";
import { Alert, formClass, Loading } from "./patterns";
import { Button } from "./ui/button";
import { Input } from "./ui/input";

/** A read as its loading line, its error with a retry, or its data. */
export const Loaded = <T,>({
  query,
  waiting = <Loading />,
  describe = (reason) => reason,
  children,
}: {
  query: UseQueryResult<T>;
  /** What stands here until the first answer. */
  waiting?: ReactNode;
  /** Puts the error into words that say which read it was. */
  describe?: (reason: string) => string;
  children: (data: T) => ReactNode;
}) => {
  const { data, error, errorUpdateCount } = query;
  // Open screens read again by themselves, and each new read drops the error of
  // the last one. It stays here so that the message does not come and go, until
  // the person asks again or `query` is another read, which has no errors yet.
  const [failure, setFailure] = useState(error);
  const [retried, setRetried] = useState<Error | null>(null);
  if (error && error !== failure) setFailure(error);
  if (data !== undefined) return <>{children(data)}</>;
  if (failure && failure !== retried && errorUpdateCount > 0)
    return (
      <Alert
        retry={() => {
          setRetried(failure);
          void query.refetch();
        }}
      >
        {describe(messageOf(failure))}
      </Alert>
    );
  return waiting;
};

/** The end of a form: what went wrong, then cancel and submit. */
export const FormFooter = ({
  error,
  label,
  pending = false,
  disabled = false,
  destructive = false,
  cancel,
  children,
}: {
  error?: unknown;
  label: string;
  pending?: boolean;
  disabled?: boolean;
  destructive?: boolean;
  cancel?: () => void;
  /** Another way out, beside the button that submits. */
  children?: ReactNode;
}) => {
  const { t } = useI18n();
  return (
    <>
      {error != null && <Alert>{messageOf(error)}</Alert>}
      <div className="flex flex-wrap justify-end gap-2">
        {cancel && (
          <Button type="button" variant="ghost" onClick={cancel}>
            {t("cancel")}
          </Button>
        )}
        {children}
        <Button
          type="submit"
          variant={destructive ? "destructive" : "default"}
          disabled={pending || disabled}
        >
          {label}
        </Button>
      </div>
    </>
  );
};

/**
 * Submits without leaving the page. In React an event of a dialog also reaches
 * the form that opened it, and that form must not be sent along with it.
 */
export const onSubmit = (
  run: (values: FormData, form: HTMLFormElement) => void,
) => {
  return (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    event.stopPropagation();
    run(new FormData(event.currentTarget), event.currentTarget);
  };
};

/** Asks before an action that cannot simply be undone. */
export const ConfirmDialog = ({
  title,
  children,
  label,
  destructive = true,
  typed,
  pending,
  error,
  confirm,
  close,
}: {
  title: string;
  children: ReactNode;
  label: string;
  /** Whether it destroys something, rather than hand it on. */
  destructive?: boolean;
  /** The person types `value` to show they read which thing it is. */
  typed?: { label: string; value: string };
  pending: boolean;
  error: unknown;
  confirm: () => void;
  close: () => void;
}) => {
  const [text, setText] = useState("");
  return (
    <Modal title={title} close={close}>
      <form className={formClass} onSubmit={onSubmit(confirm)}>
        <div className="grid gap-2 text-[13px] text-muted-foreground">
          {children}
        </div>
        {typed && (
          <Field label={typed.label}>
            <Input
              value={text}
              autoComplete="off"
              onChange={(event) => setText(event.target.value)}
            />
          </Field>
        )}
        <FormFooter
          destructive={destructive}
          label={label}
          pending={pending}
          disabled={typed !== undefined && text !== typed.value}
          error={error}
          cancel={close}
        />
      </form>
    </Modal>
  );
};
