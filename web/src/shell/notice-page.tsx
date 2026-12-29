import { Link } from "@tanstack/react-router";
import { Button } from "../components/ui/button";
import { AuthCard } from "./auth-card";

/** An address that opens nothing, with the way back to a Workspace. */
export function NoticePage({
  title,
  body,
  action,
}: {
  title: string;
  body: string;
  action: string;
}) {
  return (
    <AuthCard title={title}>
      <p className="text-muted-foreground">{body}</p>
      <Button asChild className="justify-self-start">
        <Link to="/">{action}</Link>
      </Button>
    </AuthCard>
  );
}
