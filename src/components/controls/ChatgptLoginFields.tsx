import { useEffect, useState } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { listen } from "@tauri-apps/api/event";
import { useTranslation } from "react-i18next";
import {
  CHATGPT_LOGIN_EVENT,
  chatgptLoginStart,
  chatgptLoginStatus,
  chatgptLogout,
  type ChatgptLoginResult,
  type ChatgptLoginStatus as Status,
} from "../../ipc";
import { extractError } from "../../ipc/errors";
import { openUrl } from "@tauri-apps/plugin-opener";
import { qk } from "../../lib/queries";
import { useUI } from "../../stores/ui";
import { useCopy } from "../../lib/useCopy";
import { FieldRow } from "./Field";
import { Button } from "./Button";

/**
 * ChatGPT Business login surface: starts the browser OAuth flow, shows the
 * signed-in account/plan projection (never tokens), and offers sign-out.
 * Mounted from the quota settings dialog when the plan is the OpenAI
 * Business built-in — the usage fetcher and the gateway upstream both
 * authenticate from this login.
 */
export function ChatgptLoginFields({ endpointId }: { endpointId: string }) {
  const { t } = useTranslation();
  const qc = useQueryClient();
  const toast = useUI((s) => s.pushToast);
  const statusQ = useQuery({
    queryKey: qk.chatgptLogin(endpointId),
    queryFn: () => chatgptLoginStatus(endpointId),
  });
  const status: Status = statusQ.data ?? {
    has_login: false,
    account_id: null,
    plan_type: null,
    expires_at_ms: null,
    token_expired: false,
  };
  const [loggingIn, setLoggingIn] = useState(false);
  const [loginError, setLoginError] = useState<string | null>(null);
  // The authorize URL — kept visible with a copy button because the system
  // browser may fail to open automatically (no default-browser association
  // etc.); the user can complete the flow manually in any browser.
  const [authUrl, setAuthUrl] = useState<string | null>(null);
  const [openFailed, setOpenFailed] = useState(false);
  const [copied, copy] = useCopy();

  // The login command resolves with the authorize URL immediately; the
  // outcome arrives later via the backend event. Listen for it while this
  // surface is mounted and refresh the status + quota data on completion.
  useEffect(() => {
    const un = listen<ChatgptLoginResult>(CHATGPT_LOGIN_EVENT, (e) => {
      if (e.payload.endpoint_id !== endpointId) return;
      setLoggingIn(false);
      setAuthUrl(null);
      if (e.payload.ok) {
        toast(t("quota.chatgptLoginOk"), "success");
      } else {
        setLoginError(e.payload.error ?? t("quota.chatgptLoginFailed"));
      }
      void qc.invalidateQueries({ queryKey: qk.chatgptLogin(endpointId) });
      void qc.invalidateQueries({ queryKey: qk.endpointQuota(endpointId) });
    });
    return () => {
      void un.then((f) => f());
    };
  }, [endpointId, qc, t, toast]);

  const startLogin = async () => {
    setLoggingIn(true);
    setLoginError(null);
    setOpenFailed(false);
    try {
      const url = await chatgptLoginStart(endpointId);
      setAuthUrl(url);
      // Browser auto-open is best-effort — when it fails (or nothing pops),
      // the URL row below carries copy + reopen so the flow still completes.
      try {
        await openUrl(url);
      } catch {
        setOpenFailed(true);
      }
    } catch (err) {
      setLoggingIn(false);
      setLoginError(extractError(err) ?? String(err));
    }
  };

  const signOut = async () => {
    try {
      await chatgptLogout(endpointId);
    } finally {
      await qc.invalidateQueries({ queryKey: qk.chatgptLogin(endpointId) });
      await qc.invalidateQueries({ queryKey: qk.endpointQuota(endpointId) });
    }
  };

  return (
    <div className="border-t border-border pt-3 space-y-2.5">
      <FieldRow label={t("quota.chatgptAccount")}>
        <span className="font-mono text-xs text-fg">
          {status.has_login ? status.account_id : t("quota.chatgptNotLoggedIn")}
        </span>
      </FieldRow>
      {status.has_login && (
        <>
          {status.plan_type && (
            <FieldRow label={t("quota.chatgptPlan")}>
              <span className="font-mono text-xs text-fg">{status.plan_type}</span>
            </FieldRow>
          )}
          {status.token_expired && (
            <p className="prose text-xs text-warning leading-relaxed">
              {t("quota.chatgptTokenExpired")}
            </p>
          )}
        </>
      )}
      <div className="flex items-center justify-end gap-3">
        {status.has_login && (
          <Button variant="ghost" size="sm" disabled={loggingIn} onClick={signOut}>
            {t("quota.chatgptLogout")}
          </Button>
        )}
        <Button
          variant="primary"
          size="sm"
          loading={loggingIn}
          disabled={loggingIn}
          onClick={startLogin}
        >
          {t("quota.chatgptLogin")}
        </Button>
      </div>
      {authUrl && (
        <div className="space-y-1.5 border-t border-border pt-2.5">
          <FieldRow label={t("quota.chatgptAuthUrl")}>
            <span className="max-w-96 truncate font-mono text-2xs text-subtle" title={authUrl}>
              {authUrl}
            </span>
          </FieldRow>
          <div className="flex items-center justify-end gap-3">
            <Button variant="ghost" size="sm" onClick={() => void copy(authUrl)}>
              {copied ? t("quota.chatgptCopied") : t("quota.chatgptCopyUrl")}
            </Button>
            <Button
              variant="ghost"
              size="sm"
              onClick={() => {
                openUrl(authUrl).catch(() => setOpenFailed(true));
              }}
            >
              {t("quota.chatgptReopenBrowser")}
            </Button>
          </div>
          {openFailed && (
            <p className="prose text-xs text-warning leading-relaxed">
              {t("quota.chatgptOpenFailed")}
            </p>
          )}
        </div>
      )}
      {loggingIn && (
        <p className="prose text-xs text-subtle leading-relaxed">
          {t("quota.chatgptWaiting")}
        </p>
      )}
      {loginError && (
        <p className="font-mono text-xs text-danger">{loginError}</p>
      )}
      <p className="prose text-xs text-subtle leading-relaxed">
        {t("quota.chatgptHint")}
      </p>
    </div>
  );
}
