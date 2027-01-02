import {
  useQuery,
  useQueryClient,
  type UseQueryResult,
} from "@tanstack/react-query";
import {
  createContext,
  Suspense,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from "react";
import { signInMethods } from "@slots/sign-in";
import { queries } from "./api/queries";
import { messageOf } from "./api/errors";
import type { Session } from "./api/types";
import type { SignInMethod } from "./slots/types";
import { Alert, Loading } from "./components/patterns";
import { Button } from "./components/ui/button";
import { desktopAvailable } from "./desktop";
import { usePreferences } from "./preferences";
import { AuthCard } from "./shell/auth-card";
import { ServerNote } from "./shell/server-list";
import {
  AUTHENTICATION_EXPIRED,
  endRequests,
  sessionFetch,
  signIn,
  signOut,
} from "./transport";
import { localized, useCopy } from "./ui";
import { useActivityReports } from "./use-activity";

const copy = localized(
  {
    title: "Sign in to Aidash",
    intro:
      "First-time sign-in automatically provisions your private Personal Tenant and Workspace.",
    signIn: "Sign in",
    signingIn: "Redirecting to sign-in…",
    expired: "Your session has expired. Sign in again to continue.",
    unavailable: "Unable to reach the Aidash server.",
    otherLanguage: "日本語",
  },
  {
    title: "Aidash にサインイン",
    intro:
      "初回サインイン時に、あなた専用の個人テナントとワークスペースが自動作成されます。",
    signIn: "サインイン",
    signingIn: "サインイン画面へ移動中…",
    expired:
      "セッションの有効期限が切れました。続行するには再度サインインしてください。",
    unavailable: "Aidash サーバーに接続できません。",
    otherLanguage: "English",
  },
);

type SessionValue = {
  session: Session;
  /** The `provider` of a build that adds sign-in methods, or `null`. */
  provider: string | null;
  logOut: (allDevices: boolean) => Promise<void>;
};
const SessionContext = createContext<SessionValue | null>(null);
export const useSession = (): SessionValue => {
  const value = useContext(SessionContext);
  if (!value) throw new Error("useSession needs a SessionGate");
  return value;
};

/** Only a build with its own sign-in methods has to ask which one applies. */
const asksProvider = Object.keys(signInMethods).length > 0;
const useSignInConfiguration = () => {
  return useQuery({
    queryKey: ["sign-in-configuration"],
    enabled: asksProvider,
    queryFn: async () => {
      const response = await sessionFetch("/auth/config", {
        cache: "no-store",
      });
      if (!response.ok) throw new Error(`HTTP ${response.status}`);
      return (await response.json()) as { provider?: string };
    },
    staleTime: Infinity,
  });
};

/** The card while the server has not said what to show. */
const Asking = ({ query }: { query: UseQueryResult }) => {
  const text = useCopy(copy);
  return (
    <AuthCard title="Aidash">
      {query.isError ? (
        <Alert retry={() => void query.refetch()}>
          {text.unavailable} {messageOf(query.error)}
        </Alert>
      ) : (
        <Loading />
      )}
      <ServerNote />
    </AuthCard>
  );
};

/** Shows its children to a signed-in person and the sign-in card to others. */
export const SessionGate = ({ children }: { children: ReactNode }) => {
  const client = useQueryClient();
  const text = useCopy(copy);
  const session = useQuery(queries.session());
  const configuration = useSignInConfiguration();
  const provider = configuration.data?.provider ?? null;
  const [ended, setEnded] = useState(false);
  const leave = useCallback(() => {
    endRequests();
    client.setQueryData(queries.session().queryKey, null);
    client.removeQueries({
      predicate: ({ queryKey }) =>
        !["session", "sign-in-configuration"].includes(String(queryKey[0])),
    });
  }, [client]);
  useEffect(() => {
    const expired = () => {
      if (client.getQueryData(queries.session().queryKey)) setEnded(true);
      leave();
    };
    window.addEventListener(AUTHENTICATION_EXPIRED, expired);
    return () => window.removeEventListener(AUTHENTICATION_EXPIRED, expired);
  }, [client, leave]);
  // Another tab can sign somebody else in. Loading the page again leaves
  // nothing of the previous person in memory.
  const identity = session.data?.identity_id;
  useActivityReports(identity !== undefined);
  const signedIn = useRef(identity);
  useEffect(() => {
    if (identity && signedIn.current && signedIn.current !== identity)
      window.location.replace("/");
    if (identity) signedIn.current = identity;
  }, [identity]);
  const value = useMemo(
    () =>
      session.data
        ? {
            session: session.data,
            provider,
            logOut: async (allDevices: boolean) => {
              await signOut(allDevices);
              leave();
            },
          }
        : null,
    [session.data, provider, leave],
  );
  if (value) return <SessionContext value={value}>{children}</SessionContext>;
  if (!session.isSuccess) return <Asking query={session} />;
  if (asksProvider && !configuration.isSuccess)
    return <Asking query={configuration} />;
  return (
    <SignInCard
      method={provider ? signInMethods[provider] : undefined}
      notice={ended ? text.expired : text.intro}
      signedIn={() => {
        setEnded(false);
        return client.invalidateQueries(queries.session());
      }}
    />
  );
};

const SignInCard = ({
  method,
  notice,
  signedIn,
}: {
  /** The build's own method, whose page at `/sign-in` takes over. */
  method?: SignInMethod;
  notice: string;
  /** The desktop app stays on this page, so it reads its new session here. */
  signedIn: () => Promise<void>;
}) => {
  const { locale, setLocale } = usePreferences();
  const text = useCopy(copy);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const start = async () => {
    const { pathname, search } = window.location;
    const returnTo = pathname === "/sign-in" ? "/" : pathname + search;
    if (method) {
      const query = new URLSearchParams({ return_to: returnTo });
      window.location.assign(`/sign-in?${query}`);
      return;
    }
    setBusy(true);
    setError("");
    try {
      await signIn(returnTo);
      if (desktopAvailable()) await signedIn();
    } catch (reason) {
      setError(messageOf(reason));
    } finally {
      setBusy(false);
    }
  };
  return (
    <AuthCard
      title={text.title}
      action={
        <Button
          variant="ghost"
          size="sm"
          type="button"
          onClick={() => setLocale(locale === "ja-JP" ? "en-US" : "ja-JP")}
        >
          {text.otherLanguage}
        </Button>
      }
    >
      <p className="text-muted-foreground">{notice}</p>
      {error && <Alert>{error}</Alert>}
      <Button
        size="lg"
        type="button"
        disabled={busy}
        onClick={() => void start()}
      >
        {busy ? text.signingIn : (method?.label[locale] ?? text.signIn)}
      </Button>
      <ServerNote />
    </AuthCard>
  );
};

/** `/sign-in`: the page of a build whose provider signs in on this origin. */
export const SignInPage = () => {
  const { locale, setLocale } = usePreferences();
  const configuration = useSignInConfiguration();
  if (asksProvider && !configuration.isSuccess)
    return <Asking query={configuration} />;
  const method = signInMethods[configuration.data?.provider ?? ""];
  if (!method)
    return (
      <SignInCard
        notice={copy[locale].intro}
        signedIn={async () => window.location.assign("/")}
      />
    );
  return (
    <Suspense
      fallback={
        <AuthCard title="Aidash">
          <Loading />
        </AuthCard>
      }
    >
      <method.Page locale={locale} setLocale={setLocale} />
    </Suspense>
  );
};
