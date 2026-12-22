// Cline OAuth — the connect flow, status display, and callback banner shared by
// the console accounts page and the provider-detail page.
//
// HOW THE CONNECT FLOW WORKS
// --------------------------
// The login URL is minted by POST /admin/cline/oauth/auto-connect: it builds an
// auth_url whose callback_url is wiwi's own /cline/oauth/callback, guarded by a
// single-use state token. If Cline honours callback_url, the browser returns to
// this console on its own and the account connects by itself — the banner hook
// in pages/cline-hooks.ts surfaces ?cline_connected / ?cline_error. Cline's
// Google OAuth currently ignores both callback_url and redirect_uri and lands
// the browser on its own origin at `https://app.cline.bot/auth/callback?code=…`,
// so the return leg is dormant in practice until Cline honours the parameter
// (REMINDERS.md).
//
// Connecting genuinely means: open Cline's login, sign in, copy the callback
// URL out of the address bar, paste it back. This dialog makes that manual step
// the explicit, guided thing it actually is, while still routing the login link
// through the redirect pipeline — the day Cline honours callback_url, the same
// button goes one-click with no UI change.

import { useEffect, useRef, useState } from "react";
import { useMutation, useQueryClient } from "@tanstack/react-query";
import {
  Check,
  ChevronDown,
  Loader2,
  LogIn,
  RefreshCcw,
  Unlink,
} from "lucide-react";
import { clineAutoConnect, clineConnect, clineDisconnect } from "@/api/client";
import { Alert, Badge, Button, CopyButton, Dialog, Field, Input } from "@/components/ui";
import { describeClinePaste } from "@/pages/cline-hooks";
import type { ClineCallbackResult, ClineStatusQuery } from "@/pages/cline-hooks";

// -- status display -------------------------------------------------------------

/** Four-way status. The old badge had no `isError` branch, so a failed status
 *  poll fell through to the same grey "not connected" as a genuinely
 *  disconnected account — inviting a re-connect of an account that was fine.
 *  `clineStatus` 404s for an unknown provider (app.py:5692), so this branch
 *  fires on real conditions, not just theoretical ones. */
export function ClineStatusBadge(props: { q: ClineStatusQuery }) {
  const { q } = props;
  if (q.isPending && !q.data) return <Badge tone="gray">checking…</Badge>;
  if (q.isError) return <Badge tone="red">status unavailable</Badge>;
  if (!q.data?.connected) return <Badge tone="gray">not connected</Badge>;
  if (q.data.needs_refresh) return <Badge tone="amber">expires soon</Badge>;
  return <Badge tone="green">connected</Badge>;
}

/** Re-fetch an account's status, with the pending state made visible. The old
 *  "Recheck" button shared a glyph with "Refresh token" and gave no feedback at
 *  all, so clicking it looked like nothing happened for up to 30s. */
export function StatusRefreshButton(props: { q: ClineStatusQuery; label?: string }) {
  const busy = props.q.isFetching;
  return (
    <Button
      variant="ghost"
      className="min-h-11"
      disabled={busy}
      onClick={() => props.q.refetch()}
    >
      {busy ? (
        <Loader2 size={14} className="animate-spin motion-reduce:animate-none" />
      ) : (
        <RefreshCcw size={14} />
      )}
      {busy ? "Checking…" : (props.label ?? "Recheck status")}
    </Button>
  );
}

// -- paste detection ------------------------------------------------------------

function PasteReadout(props: { raw: string }) {
  const shape = describeClinePaste(props.raw);
  if (shape.kind === "empty") return null;
  if (shape.kind === "url") {
    return (
      <p className="mt-2 flex items-start gap-1.5 text-[12px] text-[var(--admin-success)]">
        <Check size={13} className="mt-0.5 shrink-0" aria-hidden />
        <span>
          Detected a callback URL from <span className="font-mono">{shape.host}</span> —{" "}
          {shape.codeLength}-character authorization code.
        </span>
      </p>
    );
  }
  if (shape.kind === "blob") {
    return (
      <p className="mt-2 flex items-start gap-1.5 text-[12px] text-[var(--admin-success)]">
        <Check size={13} className="mt-0.5 shrink-0" aria-hidden />
        <span>Detected a bare authorization code — {shape.codeLength} characters.</span>
      </p>
    );
  }
  return (
    <Alert tone="warning" className="mt-2" icon={null}>
      That URL has no <code className="font-mono">code</code> parameter. Copy the address
      bar after Cline shows its callback page.
    </Alert>
  );
}

// return_path must live under /console/ (the backend rejects anything else)
// and land on a page that renders the callback banner — the accounts page and
// the provider-detail page both do.
function consoleReturnPath(): string {
  const p = window.location.pathname;
  return p.startsWith("/console/") ? p : "/console/oauth";
}

// -- connect dialog -------------------------------------------------------------

const STEP_TITLES = ["Open Cline login", "Copy the callback URL", "Paste to connect"] as const;

export function ClineConnectDialog(props: {
  open: boolean;
  provider: string;
  /** No pool key means nothing can receive the token, so the flow is blocked. */
  hasKeys: boolean;
  onClose: () => void;
  onConnected: (email: string | null) => void;
}) {
  const qc = useQueryClient();
  const statusKey = ["cline-oauth-status", props.provider];

  const [authUrl, setAuthUrl] = useState<string | null>(null);
  const [fetchError, setFetchError] = useState<string | null>(null);
  const [expanded, setExpanded] = useState<1 | 2 | 3>(1);
  const [confirmedCopy, setConfirmedCopy] = useState(false);
  const [paste, setPaste] = useState("");
  const [connectError, setConnectError] = useState<string | null>(null);
  // A mutation, not a query: each call mints a fresh pending session and URL,
  // so it must not be served from cache across dialog openings.
  const loginUrl = useMutation({
    mutationFn: () => clineAutoConnect(props.provider, consoleReturnPath()),
  });
  const { mutate: requestLoginUrl } = loginUrl;

  const bodyRefs = useRef<(HTMLDivElement | null)[]>([]);
  const openedRef = useRef(false);

  useEffect(() => {
    if (!props.open) {
      openedRef.current = false;
      return;
    }
    if (openedRef.current) return;
    openedRef.current = true;
    setAuthUrl(null);
    setFetchError(null);
    setExpanded(1);
    setConfirmedCopy(false);
    setPaste("");
    setConnectError(null);
    requestLoginUrl(undefined, {
      onSuccess: (d) => {
        setAuthUrl(d.auth_url);
        setExpanded(2);
      },
      onError: (e) => setFetchError(e.message),
    });
  }, [props.open, props.provider, requestLoginUrl]);

  // Expanding a step moves focus into it, so a keyboard user is never left on a
  // header that just collapsed out from under them. Skipped on the initial open
  // (nothing to move away from, and stealing focus off the step 1 header reads
  // as a glitch).
  const wasExpanded = useRef<1 | 2 | 3>(expanded);
  useEffect(() => {
    if (wasExpanded.current === expanded) return;
    wasExpanded.current = expanded;
    const el = bodyRefs.current[expanded - 1];
    const first = el?.querySelector<HTMLElement>(
      "a[href], button:not([disabled]), input:not([disabled]), textarea:not([disabled])",
    );
    first?.focus();
  }, [expanded]);

  const connect = useMutation({
    mutationFn: (code: string) => clineConnect(props.provider, code),
    onSuccess: (d) => {
      setConnectError(null);
      void qc.invalidateQueries({ queryKey: statusKey });
      void qc.invalidateQueries({ queryKey: ["providers"] });
      props.onConnected(d.email);
      props.onClose();
    },
    onError: (e) => setConnectError(e.message),
  });

  const stepDone = [authUrl !== null, confirmedCopy, false];
  const busy = connect.isPending;

  const submit = () => {
    if (!paste.trim() || busy) return;
    connect.mutate(paste.trim());
  };

  return (
    <Dialog
      open={props.open}
      onClose={props.onClose}
      icon={LogIn}
      size="3xl"
      contained
      title={`Connect ${props.provider}`}
      subtitle="If Cline returns to this console, the account connects itself — otherwise paste the callback URL back by hand."
      footer={
        <>
          <Button variant="ghost" className="min-h-11" onClick={props.onClose} disabled={busy}>
            Cancel
          </Button>
          <Button
            className="min-h-11"
            disabled={!paste.trim() || busy || !props.hasKeys}
            onClick={submit}
          >
            {busy ? (
              <Loader2 size={14} className="animate-spin motion-reduce:animate-none" />
            ) : null}
            {busy ? "Connecting…" : "Connect account"}
          </Button>
        </>
      }
    >
      <div className="min-h-0 flex-1 space-y-2 overflow-y-auto pr-1">
        {!props.hasKeys && (
          <Alert tone="warning">
            This account has no pool keys, so there is nowhere for the access token to
            land. Add a key on the provider detail page first.
          </Alert>
        )}
        {fetchError && (
          <Alert tone="danger" title="Could not start the Cline login">
            {fetchError}
          </Alert>
        )}

        <ol className="space-y-2">
          {STEP_TITLES.map((title, i) => {
            const n = (i + 1) as 1 | 2 | 3;
            const done = stepDone[n - 1];
            const open = expanded === n;
            const disabled = n === 3 && !authUrl;
            return (
              <li
                key={title}
                className={`rounded-lg border ${
                  open
                    ? "border-[var(--admin-border-hover)] bg-white/[0.02]"
                    : "border-[var(--admin-border)]"
                }`}
              >
                <button
                  type="button"
                  disabled={disabled}
                  aria-expanded={open}
                  aria-current={open ? "step" : undefined}
                  onClick={() => setExpanded(open ? ((n === 3 ? 2 : n) as 1 | 2 | 3) : n)}
                  className="flex min-h-11 w-full items-center gap-3 px-3 py-2.5 text-left disabled:cursor-not-allowed disabled:opacity-50"
                >
                  <span
                    aria-hidden
                    className={`flex h-6 w-6 shrink-0 items-center justify-center rounded-full text-[11px] font-semibold ${
                      done
                        ? "bg-[var(--admin-success)]/15 text-[var(--admin-success)]"
                        : open
                          ? "bg-[var(--admin-accent)]/15 text-[var(--admin-accent)]"
                          : "bg-white/[0.06] text-[var(--admin-text-dim)]"
                    }`}
                  >
                    {done ? <Check size={13} /> : n}
                  </span>
                  <span className="min-w-0 flex-1">
                    <span className="block text-[13px] font-medium text-[var(--admin-text)]">
                      {title}
                    </span>
                    <span className="sr-only">
                      Step {n} of 3{open ? " (current)" : done ? " (done)" : ""}
                    </span>
                  </span>
                  {!disabled && (
                    <ChevronDown
                      size={15}
                      aria-hidden
                      className={`shrink-0 text-[var(--admin-text-dim)] transition-transform ${
                        open ? "rotate-180" : ""
                      }`}
                    />
                  )}
                </button>

                {open && (
                  <div
                    ref={(el) => {
                      bodyRefs.current[i] = el;
                    }}
                    className="space-y-3 border-t border-[var(--admin-border)] px-3 pb-3.5 pt-3"
                  >
                    {n === 1 && (
                      <>
                        <p className="text-[12px] leading-relaxed text-[var(--admin-text-muted)]">
                          Open Cline's login page and sign in with the account you want to
                          connect. If the new tab does not open, copy the link below and
                          paste it into your browser.
                        </p>
                        {loginUrl.isPending ? (
                          <div className="flex items-center gap-2 text-[12px] text-[var(--admin-text-muted)]">
                            <Loader2
                              size={13}
                              className="animate-spin motion-reduce:animate-none"
                              aria-hidden
                            />
                            Preparing the login link…
                          </div>
                        ) : authUrl ? (
                          <div className="flex flex-col gap-2 sm:flex-row sm:items-center">
                            <Input
                              readOnly
                              value={authUrl}
                              aria-label="Cline login URL"
                              onFocus={(e) => e.currentTarget.select()}
                              className="min-w-0 flex-1 font-mono text-[12px]"
                            />
                            <div className="flex shrink-0 gap-2">
                              <CopyButton text={authUrl} className="min-h-11" />
                              <Button
                                href={authUrl}
                                target="_blank"
                                rel="noopener noreferrer"
                                className="min-h-11"
                              >
                                <LogIn size={14} aria-hidden />
                                Open login
                              </Button>
                            </div>
                          </div>
                        ) : (
                          <Button
                            variant="ghost"
                            className="min-h-11"
                            onClick={() =>
                              requestLoginUrl(undefined, {
                                onSuccess: (d) => setAuthUrl(d.auth_url),
                                onError: (e) => setFetchError(e.message),
                              })
                            }
                          >
                            <RefreshCcw size={14} aria-hidden />
                            Try again
                          </Button>
                        )}
                      </>
                    )}

                    {n === 2 && (
                      <>
                        <p className="text-[12px] leading-relaxed text-[var(--admin-text-muted)]">
                          After signing in, Cline shows a page at{" "}
                          <span className="font-mono text-[11px]">
                            https://app.cline.bot/auth/callback?code=…
                          </span>
                          . Copy that entire URL from your browser's address bar.
                        </p>
                        <Button
                          variant={confirmedCopy ? "ghost" : "primary"}
                          className="min-h-11"
                          onClick={() => setExpanded(3)}
                        >
                          {confirmedCopy ? (
                            <Check size={14} aria-hidden />
                          ) : (
                            <LogIn size={14} aria-hidden />
                          )}
                          {confirmedCopy ? "Copied — paste it below" : "I copied it"}
                        </Button>
                      </>
                    )}

                    {n === 3 && (
                      <>
                        <Field
                          label="Callback URL or authorization code"
                          hint="Paste the whole address-bar URL, or just the code parameter from it."
                        >
                          <textarea
                            className="admin-input min-h-20 resize-none font-mono text-[12px]"
                            value={paste}
                            readOnly={busy}
                            onChange={(e) => setPaste(e.target.value)}
                            onKeyDown={(e) => {
                              if (e.key === "Enter" && (e.metaKey || e.ctrlKey)) submit();
                            }}
                            autoComplete="off"
                            spellCheck={false}
                          />
                        </Field>
                        <PasteReadout raw={paste} />
                        {connectError && (
                          <Alert tone="danger" title="Could not connect">
                            {connectError}
                          </Alert>
                        )}
                      </>
                    )}
                  </div>
                )}
              </li>
            );
          })}
        </ol>
      </div>
    </Dialog>
  );
}

/** Button that opens the guided connect flow for one account. */
export function ClineConnectButton(props: {
  provider: string;
  hasKeys: boolean;
}) {
  const [open, setOpen] = useState(false);
  const [email, setEmail] = useState<string | null>(null);
  return (
    <>
      <Button className="min-h-11" onClick={() => setOpen(true)}>
        <LogIn size={14} aria-hidden />
        Connect
      </Button>
      <ClineConnectDialog
        open={open}
        provider={props.provider}
        hasKeys={props.hasKeys}
        onClose={() => setOpen(false)}
        onConnected={setEmail}
      />
      {email && <span className="sr-only" role="status">Connected as {email}</span>}
    </>
  );
}

// -- disconnect -----------------------------------------------------------------

export function DisconnectDialog(props: {
  open: boolean;
  provider: string;
  onClose: () => void;
  onError: (m: string) => void;
  onDisconnected: () => void;
}) {
  const qc = useQueryClient();
  const disconnect = useMutation({
    mutationFn: () => clineDisconnect(props.provider),
    onSuccess: () => {
      void qc.invalidateQueries({ queryKey: ["cline-oauth-status", props.provider] });
      void qc.invalidateQueries({ queryKey: ["providers"] });
      props.onDisconnected();
      props.onClose();
    },
    onError: (e) => props.onError(e.message),
  });

  return (
    <Dialog
      open={props.open}
      onClose={props.onClose}
      icon={Unlink}
      title={`Disconnect ${props.provider}?`}
      subtitle="Requests routed to this account will stop working until you connect again."
      footer={
        <>
          <Button variant="ghost" className="min-h-11" onClick={props.onClose}>
            Cancel
          </Button>
          <Button
            variant="danger"
            className="min-h-11"
            disabled={disconnect.isPending}
            onClick={() => disconnect.mutate()}
          >
            {disconnect.isPending ? (
              <Loader2 size={14} className="animate-spin motion-reduce:animate-none" />
            ) : (
              <Unlink size={14} aria-hidden />
            )}
            {disconnect.isPending ? "Disconnecting…" : "Disconnect"}
          </Button>
        </>
      }
    >
      <p className="text-[13px] leading-relaxed text-[var(--admin-text-muted)]">
        Clears the stored OAuth tokens. The pool key keeps its last access token until
        you reconnect or replace it, and any model group still pointing at this account
        will have no working deployment.
      </p>
    </Dialog>
  );
}

// -- callback banner ------------------------------------------------------------

/** Page-level rendering of the callback result.
 *
 *  Rendered once for the page rather than inside each account card: the old code
 *  matched `callbackResult.provider === p.name` and passed `null` to every card
 *  when the param was missing, so a real round-trip could complete and show the
 *  operator nothing — and because `_stripClineParams` had already cleared the
 *  URL, the information was gone rather than merely hidden. At page level there
 *  is no key to mismatch, and the dismiss button makes it closable. */
export function ClineCallbackAlert(props: {
  result: ClineCallbackResult | null;
  onDismiss: () => void;
}) {
  const r = props.result;
  if (!r) return null;
  if (r.ok) {
    return (
      <Alert tone="success" onDismiss={props.onDismiss}>
        Connected{r.provider ? ` — ${r.provider}` : ""}
        {r.email ? ` as ${r.email}` : ""}.
      </Alert>
    );
  }
  return (
    <Alert
      tone="danger"
      onDismiss={props.onDismiss}
      title={r.provider ? `Could not connect ${r.provider}` : "Could not connect"}
    >
      {r.error}
    </Alert>
  );
}
