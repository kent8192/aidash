import {
  Dialog,
  DialogContent,
  DialogHeader,
  DialogTitle,
} from "./components/ui/dialog";
import {
  createContext,
  cloneElement,
  useId,
  type ReactElement,
  useContext,
  type ReactNode,
  type RefObject,
} from "react";
import en from "./locales/en-US.json";
import ja from "./locales/ja-JP.json";
import { cn } from "./lib/utils";
export type Locale = "en-US" | "ja-JP";
export const LocaleContext = createContext<Locale>("ja-JP");
export type CopyKey = keyof typeof en;
/** Shared copy by key; a screen's own words live in its `localized` copy. */
export const useI18n = () => {
  const locale = useContext(LocaleContext);
  const dictionary: Record<CopyKey, string> = locale === "ja-JP" ? ja : en;
  const t = (key: CopyKey) => dictionary[key];
  return { locale, t };
};
/** One screen's copy; a key that only one language has does not compile. */
export const localized = <T,>(english: T, japanese: NoInfer<T>) => {
  return { "en-US": english, "ja-JP": japanese } satisfies Record<Locale, T>;
};
export const useCopy = <T,>(copy: Record<Locale, T>): T => {
  return copy[useContext(LocaleContext)];
};
export type StatusTone = "brand" | "success" | "warning" | "danger" | "neutral";
export const JsonView = ({ value }: { value: unknown }) => {
  return (
    <pre className="max-h-96 overflow-auto rounded-md border border-border bg-background p-3 font-mono text-xs leading-relaxed text-muted-foreground [overflow-wrap:anywhere] whitespace-pre-wrap">
      {typeof value === "string" ? value : JSON.stringify(value, null, 2)}
    </pre>
  );
};
export const Field = ({
  label,
  hint,
  className,
  children,
}: {
  label: string;
  /** Help the control names as its description. */
  hint?: ReactNode;
  className?: string;
  children: ReactElement<{ id?: string; "aria-describedby"?: string }>;
}) => {
  const generatedId = useId();
  const id = children.props.id ?? generatedId;
  const hintId = `${id}-hint`;
  return (
    <div className={cn("grid min-w-0 content-start gap-1.5", className)}>
      <label htmlFor={id} className="text-xs font-medium text-muted-foreground">
        {label}
      </label>
      {cloneElement(children, {
        id,
        ...(hint ? { "aria-describedby": hintId } : {}),
      })}
      {hint && (
        <p
          id={hintId}
          className="max-w-[72ch] text-xs leading-relaxed text-muted-foreground"
        >
          {hint}
        </p>
      )}
    </div>
  );
};
export const Modal = ({
  title,
  children,
  close,
  wide = false,
  initialFocus,
}: {
  title: string;
  children: ReactNode;
  close: () => void;
  wide?: boolean;
  /** Gets the focus instead of the first thing that can. */
  initialFocus?: RefObject<HTMLElement | null>;
}) => {
  const { t } = useI18n();
  return (
    <Dialog
      open
      onOpenChange={(value) => {
        if (!value) close();
      }}
    >
      <DialogContent
        className={cn(
          "flex flex-col overflow-hidden",
          wide ? "max-w-4xl" : "max-w-xl",
        )}
        aria-describedby={undefined}
        closeLabel={t("close")}
        onOpenAutoFocus={(event) => {
          if (!initialFocus?.current) return;
          event.preventDefault();
          initialFocus.current.focus();
        }}
      >
        <DialogHeader className="shrink-0">
          <DialogTitle>{title}</DialogTitle>
        </DialogHeader>
        <div className="-mx-5 grid min-h-0 min-w-0 flex-1 grid-cols-[minmax(0,1fr)] content-start gap-4 overflow-y-auto px-5 pb-1">
          {children}
        </div>
      </DialogContent>
    </Dialog>
  );
};
