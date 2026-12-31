import { ExternalLink } from "lucide-react";
import { desktopAvailable } from "../desktop";
import { localized, useCopy } from "../ui";
import { CopyField } from "./copy-field";
import { Button } from "./ui/button";

const text = localized(
  { address: "Open this URL in your web browser" },
  { address: "この URL をブラウザで開いてください" },
);

/**
 * The way to a page of another service that a sign-in needs. The window of the
 * desktop app opens no page but its own, so there the person takes the address
 * to their browser.
 */
export const OutsidePage = ({
  url,
  children,
}: {
  url: string;
  children: string;
}) => {
  const copy = useCopy(text);
  if (desktopAvailable()) return <CopyField label={copy.address} value={url} />;
  return (
    <Button asChild variant="outline" size="sm" className="w-fit">
      <a href={url} target="_blank" rel="noopener noreferrer">
        <ExternalLink aria-hidden />
        {children}
      </a>
    </Button>
  );
};
