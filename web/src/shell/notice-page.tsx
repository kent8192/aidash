import { Link } from "@tanstack/react-router";
import { useContext } from "react";
import { MainColumn, ScreenHeader } from "../components/patterns";
import { Button } from "../components/ui/button";
import { TenantContext } from "../tenants/context";
import { useCopy } from "../ui";
import { AuthCard } from "./auth-card";
import { shellCopy } from "./copy";

/** An address that opens nothing, with the way back to a Workspace. */
export const NoticePage = ({
  title,
  body,
  action,
}: {
  title: string;
  body: string;
  action: string;
}) => {
  return (
    <AuthCard title={title}>
      <p className="text-muted-foreground">{body}</p>
      <Button asChild className="justify-self-start">
        <Link to="/">{action}</Link>
      </Button>
    </AuthCard>
  );
};

/** No screen has this address. The frame stays when there is one already. */
export const NotFoundPage = () => {
  const copy = useCopy(shellCopy);
  const framed = useContext(TenantContext) !== null;
  if (!framed)
    return (
      <NoticePage
        title={copy.notFound}
        body={copy.notFoundBody}
        action={copy.home}
      />
    );
  return (
    <>
      <ScreenHeader title={copy.notFound} />
      <MainColumn>
        <p className="text-muted-foreground">{copy.notFoundBody}</p>
        <Button asChild className="justify-self-start">
          <Link to="/">{copy.home}</Link>
        </Button>
      </MainColumn>
    </>
  );
};
