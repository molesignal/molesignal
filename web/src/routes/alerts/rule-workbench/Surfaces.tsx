import { Check, Database, TestTube2 } from 'lucide-react';
import * as React from 'react';
import { useTranslation } from 'react-i18next';

import { docsLocale } from '@/i18n';
import { formatDurationMicros } from '@/lib/duration';
import { ChromeButton, Dot, Pill, uiSectionTitleClass } from '@/shell/chrome';
import { ErrorState } from '@/shell/ErrorState';
import { cn } from '@/shell/lib/cn';
import { LoadingState } from '@/shell/LoadingState';
import type { SeverityThreshold } from '@/types/alerting';
import { TimeSeriesChart } from '@/viz/timeseries/TimeSeriesChart';

import { backtestRule } from './backtest';
import { BacktestSummary } from './BacktestSummary';
import { COMPARISON_LABEL } from '../alertRuleModel';

export function WorkbenchSection({
  id,
  number,
  title,
  description,
  children,
}: {
  id: string;
  number: string;
  title: string;
  description: string;
  children: React.ReactNode;
}) {
  return (
    <section id={id} data-alert-workbench-section className="min-w-0 bg-transparent">
      <header className="flex items-baseline gap-3 border-b border-bd-0 py-3.5">
        <span className="font-mono text-xs font-semibold text-indigo-soft">{number}</span>
        <div>
          <h2 className={uiSectionTitleClass}>{title}</h2>
          <p className="mt-0.5 text-xs leading-relaxed text-tx-2">{description}</p>
        </div>
      </header>
      <div className="space-y-5 pb-6 pt-5">{children}</div>
    </section>
  );
}

export function QueryPreview({
  pending,
  attempted,
  stale,
  error,
  points,
  timestamps,
  from,
  to,
  threshold,
  currentValue,
  scannedRows,
  duration,
  hours,
  groups,
  onRun,
}: {
  pending: boolean;
  attempted: boolean;
  stale: boolean;
  error: unknown;
  points: Array<{ value: number }>;
  timestamps: number[];
  from?: number;
  to?: number;
  threshold: SeverityThreshold | null;
  currentValue?: number;
  scannedRows?: number;
  /** How long the preview query took, in microseconds. */
  duration?: number;
  /**
   * How many hours the preview covers: six when left out, as a query's is. A figure of a product
   * is read over what the server chose for the rule's window, which is known once it has run.
   */
  hours?: number | null;
  /** A rule split by columns: the columns, and how many groups the preview's rows fall into. */
  groups?: { columns: string[]; count: number };
  onRun: () => void;
}) {
  const { i18n, t } = useTranslation('alerts');
  const hasData = points.length > 0;
  const backtest = React.useMemo(
    () =>
      threshold && hasData
        ? backtestRule(points.map((point) => point.value), timestamps, threshold)
        : null,
    [hasData, points, threshold, timestamps],
  );
  const docsLanguage = docsLocale(i18n.resolvedLanguage ?? i18n.language);
  return (
    <section data-alert-query-preview className="min-w-0 bg-transparent">
      <header className="flex min-h-12 items-center gap-3 border-b border-bd-0 py-3">
        <div className="min-w-0 flex-1">
          <h2 className={uiSectionTitleClass}>
            {t('workbench.preview.title')}
          </h2>
          <p className="mt-0.5 text-xs text-tx-2">
            {hours === undefined
              ? t('workbench.preview.window')
              : hours === null
                ? t('workbench.preview.window_open')
                : t('workbench.preview.window_hours', { count: hours })}
          </p>
        </div>
        <ChromeButton size="sm" onClick={onRun} disabled={pending} data-draft-ignore="">
          <TestTube2 className="h-3.5 w-3.5" />
          {pending ? t('workbench.actions.testing') : t('workbench.actions.test')}
        </ChromeButton>
      </header>
      <div className="pt-4">
        {pending ? (
          <div className="flex h-[220px] items-center justify-center">
            <LoadingState variant="list" rows={3} />
          </div>
        ) : error ? (
          <ErrorState
            error={error}
            title={t('workbench.preview.failed')}
            onRetry={onRun}
            help={{
              label: t('workbench.preview.query_docs'),
              href: `https://docs.molesignal.com/${docsLanguage}/query`,
            }}
            className="min-h-[220px] justify-center border-0 bg-transparent"
          />
        ) : stale ? (
          <PreviewMessage
            iconClassName="text-[var(--blue-ink)]"
            title={t('workbench.preview.stale')}
            description={t('workbench.preview.stale_description')}
          />
        ) : !attempted ? (
          <PreviewMessage
            title={t('workbench.preview.not_run')}
            description={t('workbench.preview.not_run_description')}
          />
        ) : !hasData ? (
          <PreviewMessage
            title={t('workbench.preview.no_data')}
            description={t('workbench.preview.no_data_description')}
          />
        ) : (
          <>
            <TimeSeriesChart
              series={[
                {
                  id: 'query-value',
                  name: t('workbench.preview.query_value'),
                  color: 'var(--chart-1)',
                  data: points.map((point) => point.value),
                  timestamps,
                },
              ]}
              height={220}
              options={{
                drawStyle: 'line',
                thresholds: threshold
                  ? [
                      {
                        value: threshold.threshold,
                        label: t('workbench.preview.threshold'),
                        color: 'var(--yellow)',
                      },
                    ]
                  : [],
                annotations: [
                  ...(backtest?.pending ?? []).map((span, index) => ({
                    id: `pending-${index}`,
                    timestamp: span.from,
                    endTimestamp: span.to,
                    label: t('workbench.preview.span_pending'),
                    color: 'var(--yellow)',
                  })),
                  ...(backtest?.firing ?? []).map((span, index) => ({
                    id: `firing-${index}`,
                    timestamp: span.from,
                    endTimestamp: span.to,
                    label: t('workbench.preview.span_firing'),
                    color: 'var(--red)',
                  })),
                ],
              }}
              {...(from !== undefined && to !== undefined
                ? { xDomain: [from, to] as [number, number] }
                : {})}
              showLegend
            />
            {backtest && threshold && <BacktestSummary backtest={backtest} threshold={threshold} />}
            <dl className="mt-3 grid grid-cols-3 gap-x-3">
              <PreviewStat
                label={t('workbench.preview.current')}
                value={formatNumber(currentValue)}
              />
              <PreviewStat
                label={t('workbench.preview.threshold')}
                value={
                  threshold
                    ? `${COMPARISON_LABEL[threshold.operator]} ${threshold.threshold}`
                    : '—'
                }
              />
              <PreviewStat
                label={t('workbench.preview.cost')}
                value={
                  scannedRows === undefined || duration === undefined
                    ? '—'
                    : `${scannedRows.toLocaleString()} · ${formatDurationMicros(duration)}`
                }
              />
            </dl>
            {groups && (
              <p className="px-1 text-xs text-tx-2">
                {t('workbench.preview.groups', { count: groups.count, columns: groups.columns.join(', ') })}
              </p>
            )}
          </>
        )}
      </div>
    </section>
  );
}

function PreviewMessage({
  title,
  description,
  iconClassName,
}: {
  title: React.ReactNode;
  description: React.ReactNode;
  iconClassName?: string;
}) {
  return (
    <div className="flex min-h-[220px] flex-col items-center justify-center text-center">
      <Database className={cn('h-7 w-7 text-tx-3', iconClassName)} />
      <div className="mt-3 text-sm font-strong text-tx-0">{title}</div>
      <div className="mt-1 max-w-sm text-xs leading-relaxed text-tx-2">
        {description}
      </div>
    </div>
  );
}

function PreviewStat({ label, value }: { label: string; value: string }) {
  return (
    <div className="min-w-0 px-1 py-2.5">
      <dt className="text-xs text-tx-3">{label}</dt>
      <dd className="mt-1 truncate font-mono text-sm font-semibold text-tx-0">{value}</dd>
    </div>
  );
}

export function ValidationSummary({
  identityReady,
  queryReady,
  thresholdsReady,
  runbookReady,
  queryLabel,
}: {
  identityReady: boolean;
  queryReady: boolean;
  thresholdsReady: boolean;
  runbookReady: boolean;
  /** What stands for the query check of a rule that runs none. */
  queryLabel?: string;
}) {
  const { t } = useTranslation('alerts');
  const items = [
    { ready: identityReady, label: t('workbench.validation.identity') },
    { ready: queryReady, label: queryLabel ?? t('workbench.validation.query') },
    { ready: thresholdsReady, label: t('workbench.validation.thresholds') },
    { ready: runbookReady, label: t('workbench.validation.runbook') },
  ];
  return (
    <section data-alert-validation className="min-w-0 bg-transparent">
      <header className="flex min-h-12 items-center gap-2 border-b border-bd-0 py-3">
        <Check className="h-4 w-4 text-[var(--green-ink)]" />
        <h2 className={uiSectionTitleClass}>
          {t('workbench.validation.title')}
        </h2>
      </header>
      <ul className="space-y-1 pt-3">
        {items.map((item) => (
          <li key={item.label} className="flex min-h-9 items-center gap-2 py-1.5">
            {item.ready ? <Dot tone="green" /> : <Dot tone="dim" />}
            <span className={cn('text-xs', item.ready ? 'text-tx-1' : 'text-tx-3')}>
              {item.label}
            </span>
            <span className="ml-auto">
              <Pill tone={item.ready ? 'green' : 'dim'}>
                {item.ready
                  ? t('workbench.validation.ready')
                  : t('workbench.validation.pending')}
              </Pill>
            </span>
          </li>
        ))}
      </ul>
    </section>
  );
}

function formatNumber(value?: number): string {
  if (value === undefined) return '—';
  if (Math.abs(value) >= 1000) {
    return value.toLocaleString(undefined, { maximumFractionDigits: 2 });
  }
  return value.toLocaleString(undefined, { maximumFractionDigits: 4 });
}
