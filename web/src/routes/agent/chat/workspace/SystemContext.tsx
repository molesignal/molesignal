import { useQuery } from '@tanstack/react-query';
import {
  Bell,
  ChevronRight,
  Clock3,
  Server,
  UserRoundCheck,
  Waypoints,
} from 'lucide-react';
import * as React from 'react';
import { useTranslation } from 'react-i18next';
import { Link } from 'react-router-dom';

import * as homeApi from '@/api/home';
import type { HomeHealthStatus } from '@/api/home';
import * as incidentsApi from '@/api/incidents';
import * as schedulesApi from '@/api/schedules';
import { MICROS_PER_DAY, MICROS_PER_HOUR } from '@/lib/duration';
import { cn } from '@/shell/lib/cn';
import { useUsers } from '@/shell/useUsers';
import { useAuthStore } from '@/stores/auth';

import { buildOnCallSnapshot } from './model';
import type { ChatContext } from './types';

type ConnectionState =
  | 'connected'
  | 'attention'
  | 'no_data'
  | 'checking'
  | 'unavailable';

const CONNECTION_DOT: Record<ConnectionState, string> = {
  connected: 'bg-green',
  attention: 'bg-orange',
  no_data: 'bg-tx-4',
  checking: 'bg-indigo',
  unavailable: 'bg-red',
};

function connectionForSignal(
  status: HomeHealthStatus | undefined,
  pending: boolean,
  error: boolean,
): ConnectionState {
  if (pending) return 'checking';
  if (error) return 'unavailable';
  if (status === 'healthy') return 'connected';
  if (status === 'degraded' || status === 'delayed') return 'attention';
  return 'no_data';
}

export interface SystemContextProps {
  context: ChatContext;
  timeLabel: string;
  variant?: 'sidebar' | 'drawer';
}

export function SystemContext({
  context,
  timeLabel,
  variant = 'sidebar',
}: SystemContextProps) {
  const { t } = useTranslation('agent');
  const orgId = useAuthStore((state) => state.ctx?.orgId ?? '');
  const users = useUsers();
  const [nowMicros, setNowMicros] = React.useState(() => Date.now() * 1_000);

  React.useEffect(() => {
    const timer = window.setInterval(
      () => setNowMicros(Date.now() * 1_000),
      60_000,
    );
    return () => window.clearInterval(timer);
  }, []);

  const homeOverview = useQuery({
    queryKey: ['home', 'overview', orgId, 3_600, 12],
    queryFn: () => homeApi.overview({ window: MICROS_PER_HOUR, bucketCount: 12 }),
    enabled: Boolean(orgId),
    retry: false,
    staleTime: 30_000,
  });
  const incidents = useQuery({
    queryKey: ['alerts', 'incidents', 'active', 7 * 86_400],
    queryFn: () =>
      incidentsApi.list({ scope: 'active', window: 7 * MICROS_PER_DAY }),
    enabled: Boolean(orgId),
    retry: false,
    staleTime: 30_000,
  });
  const schedules = useQuery({
    queryKey: ['schedules'],
    queryFn: schedulesApi.list,
    enabled: Boolean(orgId),
    retry: false,
    staleTime: 60_000,
  });

  const incidentRows = Array.isArray(incidents.data) ? incidents.data : [];
  const scheduleRows = Array.isArray(schedules.data) ? schedules.data : [];
  const onCall = buildOnCallSnapshot(scheduleRows, nowMicros);
  const onCallName = onCall?.primaryUserId
    ? users.nameOf(onCall.primaryUserId)
    : t('workspace.unassigned');
  const signalStatus = (type: 'logs' | 'metrics' | 'traces') =>
    homeOverview.data?.signals?.find((signal) => signal.streamType === type)
      ?.status;
  const connections = (['metrics', 'logs', 'traces'] as const).map((key) => ({
    key,
    state: connectionForSignal(
      signalStatus(key),
      homeOverview.isPending,
      homeOverview.isError,
    ),
  }));

  const content = (
    <>
      {/* The cards under the head bring 8px of their own: the head gives that much less below. */}
      <header className="px-4 pb-1.5 pt-3.5">
        <h2 className="type-section-title font-display-strong text-tx-0">
          {t('workspace.context_title')}
        </h2>
        <p className="mt-0.5 type-micro text-tx-3">
          {t('workspace.context_description')}
        </p>
      </header>

      <div className="min-h-0 flex-1 space-y-2 overflow-auto p-2">
        <section
          data-agent-context-section="scope"
          className="rounded-md bg-[var(--functional-surface)] px-3 py-3.5"
        >
          <h3 className="type-micro font-strong tracking-normal text-tx-3">
            {t('workspace.scope')}
          </h3>
          <dl className="mt-3 space-y-3">
            <ScopeRow
              icon={Server}
              label={t('context.service')}
              value={context.service || t('workspace.context_auto')}
            />
            <ScopeRow
              icon={Waypoints}
              label={t('context.environment')}
              value={context.environment || t('workspace.all_environments')}
            />
            <ScopeRow
              icon={Clock3}
              label={t('workspace.time_range')}
              value={timeLabel}
            />
          </dl>
        </section>

        <section
          data-agent-context-section="signals"
          className="rounded-md bg-[var(--functional-surface)] px-3 py-3.5"
        >
          <h3 className="type-micro font-strong tracking-normal text-tx-3">
            {t('workspace.signals')}
          </h3>
          <div className="mt-2.5 flex flex-wrap gap-2">
            {connections.map((connection) => (
              <span
                key={connection.key}
                className="inline-flex items-center gap-1.5 rounded-full bg-bg-2 px-2.5 py-1 type-micro text-tx-2"
              >
                <span
                  role="img"
                  aria-label={t(`workspace.connection_state.${connection.state}`)}
                  className={cn(
                    'h-1.5 w-1.5 rounded-full',
                    CONNECTION_DOT[connection.state],
                  )}
                />
                {t(`workspace.connections.${connection.key}`)}
              </span>
            ))}
          </div>
        </section>

        <ContextLink
          icon={Bell}
          label={t('workspace.active_alerts')}
          value={incidents.isPending ? '…' : incidents.isError ? '—' : incidentRows.length}
          to="/incidents/list"
          attention={incidentRows.length > 0}
        />
        <ContextLink
          icon={UserRoundCheck}
          label={t('workspace.on_call')}
          value={schedules.isPending ? '…' : schedules.isError ? '—' : onCallName}
          to={
            onCall
              ? `/oncall/schedules/${encodeURIComponent(onCall.scheduleId)}`
              : '/oncall/schedules'
          }
        />
      </div>
    </>
  );

  if (variant === 'drawer') {
    return (
      <div className="flex h-full min-h-0 flex-col bg-[var(--control-surface)]">
        {content}
      </div>
    );
  }

  return (
    <aside
      data-testid="conversation-context"
      aria-label={t('workspace.context_title')}
      className="hidden w-[260px] shrink-0 flex-col overflow-hidden rounded-md bg-[var(--control-surface)] xl:flex"
    >
      {content}
    </aside>
  );
}

function ScopeRow({
  icon: Icon,
  label,
  value,
}: {
  icon: typeof Server;
  label: string;
  value: string;
}) {
  return (
    // A `dl` holds its groups as `div`s of `dt` and `dd` alone: the icon is drawn inside the
    // term, hung in the group's leading padding.
    <div className="relative min-w-0 pl-6">
      <dt className="type-micro text-tx-3">
        <Icon aria-hidden="true" className="absolute left-0 top-0.5 h-3.5 w-3.5 text-tx-3" />
        {label}
      </dt>
      <dd className="mt-0.5 truncate type-caption font-strong text-tx-1">{value}</dd>
    </div>
  );
}

function ContextLink({
  icon: Icon,
  label,
  value,
  to,
  attention = false,
}: {
  icon: typeof Bell;
  label: string;
  value: number | string;
  to: string;
  attention?: boolean;
}) {
  return (
    <Link
      to={to}
      data-agent-context-link
      className="group flex min-h-[52px] items-center gap-2.5 rounded-md bg-[var(--functional-surface)] px-3 py-3 transition-colors duration-fast hover:bg-bg-3 focus-visible:bg-bg-3"
    >
      <Icon aria-hidden="true" className="h-3.5 w-3.5 shrink-0 text-tx-3" />
      <span className="min-w-0 flex-1 type-caption text-tx-2">{label}</span>
      <span
        className={cn(
          'max-w-[112px] truncate font-sans type-label font-strong tabular-nums text-tx-0',
          attention && 'text-[var(--orange-ink)]',
        )}
      >
        {value}
      </span>
      <ChevronRight
        aria-hidden="true"
        className="h-3.5 w-3.5 shrink-0 text-tx-4 group-hover:text-indigo group-focus-visible:text-indigo"
      />
    </Link>
  );
}
