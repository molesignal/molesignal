import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import {
  ArrowRight,
  ChevronDown,
  Plus,
  RefreshCw,
} from 'lucide-react';
import * as React from 'react';
import { useTranslation } from 'react-i18next';
import { useNavigate, useSearchParams } from 'react-router-dom';

import { ClearFiltersButton, DataTable, type DataTableColumn, TableExportButton, useTableSort } from '@/admin';
import * as streamsApi from '@/api/streams';
import {
  matchesStreamHealthFilter,
  streamHealthFilterFromParams,
  streamHealthWindowFromParams,
  type StreamHealthFilter,
} from '@/investigation/streamHealth';
import { fromMicros, toMicros } from '@/lib/duration';
import { formatMicrosActive } from '@/lib/time';
import {
  type ActionAccess,
  useActionAccess,
} from '@/product/actionAccess';
import { type ProductStateProps } from '@/product/states';
import { ListPage } from '@/product/templates';
import { ChromeButton, Pill, QueryInput } from '@/shell/chrome';
import {
  FormDrawer,
  FormField,
  FormInput,
  FormRadio,
  FormRow,
  FormSection,
  FormSelect,
  FormSubmitFooter,
  FormTextarea,
} from '@/shell/FormDrawer';
import { queryStateFor } from '@/shell/query/State';
import { StatusWord, type StatusTone } from '@/shell/StatusWord';
import { StreamTypeTag } from '@/shell/StreamTypeTag';
import { ViewTabs } from '@/shell/tabs/ViewTabs';
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from '@/shell/ui/dropdown-menu';
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/shell/ui/select';
import { toast } from '@/shell/ui/sonner';
import { Switch } from '@/shell/ui/switch';
import { formatRelativeMicros } from '@/time/relative';
import { SeverityRail } from '@/viz/SeverityRail';

import { SearchJobsEntry } from './jobs/Entry';
import {
  type DisplayStream,
  type DisplayStreamVariant,
  groupStreamsByName,
  selectStreamVariant,
} from './model';
import { streamStorageColumns } from './storageColumns';
import { StreamPagination, useStreamPagination } from './StreamPagination';
import { IntakeUsageEntry } from './usage/Entry';

type StreamType = streamsApi.StreamType;
type StreamTab = 'all' | 'logs' | 'metrics' | 'traces' | 'profiles';
type StatusFilter = StreamHealthFilter;

/** Sorted by status, what wants attention comes first. */
const STATUS_ORDER: Record<streamsApi.StreamRuntimeStatus, number> = {
  interrupted: 0,
  delayed: 1,
  unknown: 2,
  healthy: 3,
  idle: 4,
  unused: 5,
};

const STATUS_TONE: Record<streamsApi.StreamRuntimeStatus, StatusTone> = {
  healthy: 'green',
  idle: 'dim',
  delayed: 'yellow',
  interrupted: 'red',
  unused: 'dim',
  unknown: 'orange',
};

function streamTypeLabel(t: (key: string) => string, type: StreamType): string {
  if (type === 'logs' || type === 'metrics' || type === 'traces') return t(`list.tabs.${type}`);
  if (type === 'profiles') return 'Profiles';
  return t('list.tabs.extend');
}

const STREAM_TABS = ['all', 'logs', 'metrics', 'traces', 'profiles'] as const satisfies readonly StreamTab[];

const STATUS_FILTERS = [
  'all',
  'attention',
  'healthy',
  'idle',
  'delayed',
  'interrupted',
  'unused',
  'unknown',
] as const satisfies readonly StatusFilter[];

const QUERY_ACTION_CLASS =
  'inline-flex h-8 shrink-0 items-center gap-1.5 px-1.5 font-sans text-xs font-strong text-tx-1 transition-colors duration-fast hover:text-indigo-soft focus-visible:bg-indigo-dim focus-visible:text-indigo focus-visible:outline-none disabled:cursor-not-allowed disabled:text-[var(--tx-disabled)]';

function streamExplorePath(streamName: string, variant: DisplayStreamVariant): string {
  const encoded = encodeURIComponent(streamName);
  // 不可查询的源 stream 在查询界面里被隐藏，跳转查询页没有意义——直接进设置页，
  // 用户可在那里查看/切换 queryable。
  if (!variant.queryable) return `/streams/${encodeURIComponent(variant.id)}`;
  if (variant.type === 'logs') return `/logs?stream=${encoded}`;
  // 指标流装一个来源的全部指标，没有单个指标可预选。
  if (variant.type === 'metrics') return '/metrics';
  if (variant.type === 'traces') return `/traces?stream=${encoded}`;
  return `/streams/${encodeURIComponent(variant.id)}`;
}

function formatCount(value: number): string {
  if (value < 1_000) return Math.round(value).toLocaleString();
  if (value < 1_000_000) return `${(value / 1_000).toFixed(1)}K`;
  if (value < 1_000_000_000) return `${(value / 1_000_000).toFixed(1)}M`;
  return `${(value / 1_000_000_000).toFixed(2)}B`;
}

function formatRowRate(stream: DisplayStream, windowSecs: number): string {
  const status = stream.runtime?.status;
  if (status !== 'healthy' && status !== 'delayed') return '—';
  const rows = stream.runtime?.rows;
  if (rows == null || rows <= 0 || windowSecs <= 0) return '—';
  const perSecond = rows / windowSecs;
  const noun =
    stream.types.length > 1
      ? 'items'
      : stream.types[0] === 'metrics'
      ? 'points'
      : stream.types[0] === 'traces'
        ? 'spans'
        : stream.types[0] === 'profiles'
          ? 'samples'
          : 'events';
  if (perSecond >= 1) return `${formatCount(perSecond)} ${noun}/s`;
  const perMinute = perSecond * 60;
  if (perMinute >= 1) return `${formatCount(perMinute)} ${noun}/min`;
  return `${formatCount(perMinute * 60)} ${noun}/h`;
}

function formatRetentionDays(days: number[]): string {
  return days.join(' / ');
}

function StreamStatus({
  status,
  t,
}: {
  status: streamsApi.StreamRuntimeStatus;
  t: (key: string) => string;
}) {
  return (
    <span className="flex items-center gap-1.5">
      <SeverityRail severity={status} className="h-[22px] w-[2px] rounded-full" />
      <StatusWord tone={STATUS_TONE[status]} strong={status === 'interrupted' || status === 'delayed'}>
        {t(`list.status.${status}`)}
      </StatusWord>
    </span>
  );
}

export function Streams() {
  const { t, i18n } = useTranslation('streams');
  const locale = i18n.resolvedLanguage ?? i18n.language;
  const navigate = useNavigate();
  const [searchParams, setSearchParams] = useSearchParams();
  const queryClient = useQueryClient();
  const createAccess = useActionAccess({
    permission: 'streams.create',
  });
  const [tab, setTab] = React.useState<StreamTab>('all');
  const statusFilter = streamHealthFilterFromParams(searchParams);
  const requestedRuntimeWindowSecs = streamHealthWindowFromParams(searchParams);
  const [filter, setFilter] = React.useState('');
  const [creating, setCreating] = React.useState(() => searchParams.get('create') === '1');

  React.useEffect(() => {
    if (searchParams.get('create') !== '1') return;
    if (createAccess.allowed) setCreating(true);
    const next = new URLSearchParams(searchParams);
    next.delete('create');
    setSearchParams(next, { replace: true });
  }, [createAccess.allowed, searchParams, setSearchParams]);

  const listQuery = useQuery({
    queryKey: ['streams', 'list'],
    queryFn: () => streamsApi.list(),
  });
  const runtimeQuery = useQuery({
    queryKey: ['streams', 'runtime', requestedRuntimeWindowSecs],
    queryFn: () =>
      streamsApi.runtimeOverview({
        window: toMicros(requestedRuntimeWindowSecs, 's'),
        bucketCount: requestedRuntimeWindowSecs > 24 * 60 * 60 ? 28 : 24,
      }),
    refetchInterval: 60_000,
  });

  const streams: DisplayStream[] = React.useMemo(
    () => groupStreamsByName(listQuery.data ?? [], runtimeQuery.data?.streams ?? []),
    [listQuery.data, runtimeQuery.data],
  );

  const filtered = streams.filter(
    (s) =>
      (tab === 'all' || s.types.includes(tab)) &&
      (statusFilter === 'all' ||
        s.variants.some((variant) =>
          matchesStreamHealthFilter(
            variant.runtime?.status ?? 'unknown',
            statusFilter,
          ),
        )) &&
      `${s.name} ${s.description}`.toLowerCase().includes(filter.toLowerCase()),
  );
  const columns: DataTableColumn<DisplayStream>[] = [
    {
      key: 'stream',
      header: t('list.columns.stream'),
      sortable: true,
      value: (s) => s.name,
      cell: (s) => (
        <div className="min-w-0">
          <div className="flex items-center gap-2">
            <span className="truncate font-semibold text-tx-0">{s.name}</span>
            {!s.queryable && <Pill tone="dim">{t('list.not_queryable')}</Pill>}
          </div>
          {s.description && (
            <div className="mt-0.5 max-w-[260px] truncate text-xs text-tx-3">
              {s.description}
            </div>
          )}
        </div>
      ),
      width: 280,
    },
    {
      key: 'type',
      header: t('list.columns.type'),
      value: (s) => s.types.map((type) => streamTypeLabel(t, type)).join(', '),
      cell: (s) => (
        <div className="flex flex-wrap items-center gap-1">
          {s.types.map((type) => (
            <StreamTypeTag key={type} type={type} label={streamTypeLabel(t, type)} />
          ))}
        </div>
      ),
      width: 180,
    },
    {
      key: 'status',
      header: t('list.columns.status'),
      sortable: true,
      value: (s) => t(`list.status.${s.runtime?.status ?? 'unknown'}`),
      sortValue: (s) => STATUS_ORDER[s.runtime?.status ?? 'unknown'],
      cell: (s) => <StreamStatus status={s.runtime?.status ?? 'unknown'} t={t} />,
      width: 128,
    },
    {
      key: 'rate',
      header: t('list.columns.rate'),
      sortable: true,
      value: (s) => formatRowRate(s, runtimeWindowSecs),
      sortValue: (s) => s.runtime?.rows ?? null,
      cell: (s) => (
        <span className="font-mono text-xs tabular-nums text-tx-1">
          {formatRowRate(s, runtimeWindowSecs)}
        </span>
      ),
      width: 156,
    },
    {
      key: 'last_received',
      header: t('list.columns.last_received'),
      sortable: true,
      value: (s) =>
        s.runtime?.last_received_at_micros ? formatMicrosActive(s.runtime.last_received_at_micros) : '',
      sortValue: (s) => s.runtime?.last_received_at_micros ?? null,
      cell: (s) => (
        <span
          className="text-tx-2"
          title={
            s.runtime?.last_received_at_micros
              ? formatMicrosActive(s.runtime.last_received_at_micros)
              : undefined
          }
        >
          {formatRelativeMicros(
            s.runtime?.last_received_at_micros,
            locale,
          )}
        </span>
      ),
      width: 120,
    },
    ...streamStorageColumns(t),
    {
      key: 'retention',
      header: t('list.columns.retention'),
      sortable: true,
      value: (s) => (s.retentionDays.length > 0 ? formatRetentionDays(s.retentionDays) : ''),
      sortValue: (s) => (s.retentionDays.length > 0 ? Math.max(...s.retentionDays) : null),
      cell: (s) =>
        s.retentionDays.length > 0
          ? t('list.retention_days', { days: formatRetentionDays(s.retentionDays) })
          : '—',
      width: 112,
    },
    {
      key: 'actions',
      header: t('list.columns.actions'),
      cell: (s) => {
        const queryableVariants = s.variants.filter((variant) => variant.queryable);
        return (
          <div className="flex items-center justify-center">
            {queryableVariants.length <= 1 ? (
              <button
                type="button"
                className={QUERY_ACTION_CLASS}
                onClick={(event) => {
                  event.stopPropagation();
                  exploreStream(s, queryableVariants[0]);
                }}
                disabled={queryableVariants.length === 0}
              >
                {t('list.query')} <ArrowRight className="h-3 w-3" />
              </button>
            ) : (
              <DropdownMenu>
                <DropdownMenuTrigger asChild>
                  <button
                    type="button"
                    className={QUERY_ACTION_CLASS}
                    onClick={(event) => event.stopPropagation()}
                  >
                    {t('list.query')} <ChevronDown className="h-3 w-3" />
                  </button>
                </DropdownMenuTrigger>
                <DropdownMenuContent align="end">
                  {queryableVariants.map((variant) => (
                    <DropdownMenuItem
                      key={variant.id}
                      onSelect={() => exploreStream(s, variant)}
                    >
                      <ArrowRight className="h-3.5 w-3.5" />
                      {streamTypeLabel(t, variant.type)}
                    </DropdownMenuItem>
                  ))}
                </DropdownMenuContent>
              </DropdownMenu>
            )}
          </div>
        );
      },
      width: 96,
      className: 'text-center',
      headerClassName: 'text-center',
    },
  ];
  const { sort, setSort, sortedRows } = useTableSort(filtered, columns);
  const pagination = useStreamPagination(
    sortedRows,
    `${tab}:${statusFilter}:${filter}`,
  );
  const activeType = tab === 'all' ? undefined : tab;
  const openStreamDetail = React.useCallback(
    (stream: DisplayStream, variant?: DisplayStreamVariant) => {
      const selected = variant ?? selectStreamVariant(stream, activeType);
      if (!selected) return;
      navigate(`/streams/${encodeURIComponent(selected.id)}`);
    },
    [activeType, navigate],
  );

  const exploreStream = React.useCallback(
    (stream: DisplayStream, variant?: DisplayStreamVariant) => {
      const selected = variant ?? selectStreamVariant(stream, activeType, true);
      if (!selected) return;
      navigate(streamExplorePath(stream.name, selected));
    },
    [activeType, navigate],
  );

  const refresh = React.useCallback(() => {
    void Promise.all([listQuery.refetch(), runtimeQuery.refetch()]);
  }, [listQuery, runtimeQuery]);

  const state = queryStateFor({
    isLoading: listQuery.isLoading,
    isError: listQuery.isError,
    data: filtered,
  });
  const listState: ProductStateProps | null =
    state === 'loading'
      ? { variant: 'loading' }
      : state === 'error'
        ? { variant: 'error', error: listQuery.error }
        : state === 'empty' && streams.length > 0
          ? {
              variant: 'empty',
              title: t('list.no_match_title'),
              description: t('list.no_match_description'),
              action: (
                <ClearFiltersButton
                  onClear={() => {
                    setFilter('');
                    setTab('all');
                    changeStatusFilter('all');
                  }}
                />
              ),
            }
        : state === 'empty'
          ? {
              variant: 'empty',
              title: t('list.empty_title'),
              description: t('list.empty_description'),
              action: (
                <ChromeButton
                  variant="primary"
                  disabled={createAccess.disabled}
                  disabledReason={createAccess.reason}
                  onClick={() => createAccess.allowed && setCreating(true)}
                >
                  <Plus className="h-3 w-3" /> {t('list.create')}
                </ChromeButton>
              ),
            }
          : null;

  const runtimeWindowSecs =
    runtimeQuery.data != null ? fromMicros(runtimeQuery.data.window, 's') : requestedRuntimeWindowSecs;
  const generatedAt = runtimeQuery.data?.generatedAt;

  const changeStatusFilter = React.useCallback(
    (nextFilter: StatusFilter) => {
      setSearchParams((current) => {
        const next = new URLSearchParams(current);
        if (nextFilter === 'all') next.delete('status');
        else next.set('status', nextFilter);
        next.set('windowSecs', String(runtimeWindowSecs));
        return next;
      }, { replace: true });
    },
    [runtimeWindowSecs, setSearchParams],
  );

  return (
    <>
      <ListPage
        appearance="surface"
        title={t('title')}
        subtitle={t('subtitle') as string}
        toolbar={
          <>
            <IntakeUsageEntry />
            <SearchJobsEntry />
            <TableExportButton name="molesignal-streams" columns={columns} rows={sortedRows} />
            <ChromeButton onClick={refresh} disabled={listQuery.isFetching || runtimeQuery.isFetching}>
              <RefreshCw className="h-3 w-3" /> {t('list.refresh')}
            </ChromeButton>
            <ChromeButton
              variant="primary"
              disabled={createAccess.disabled}
              disabledReason={createAccess.reason}
              onClick={() => createAccess.allowed && setCreating(true)}
            >
              <Plus className="h-3 w-3" /> {t('list.create')}
            </ChromeButton>
          </>
        }
        filters={
          <div className="flex w-full flex-wrap items-center gap-3">
            <ViewTabs
              label={t('list.tabs_label')}
              value={tab}
              onValueChange={setTab}
              items={STREAM_TABS.map((kind) => ({
                key: kind,
                label: t(`list.tabs.${kind}`),
                count:
                  kind === 'all'
                    ? streams.length
                    : streams.filter((stream) => stream.types.includes(kind)).length,
              }))}
            />
            <QueryInput
              value={filter}
              onChange={setFilter}
              placeholder={t('list.search_placeholder') ?? ''}
              className="h-8 min-w-[180px] max-w-[280px] flex-1"
            />
            <Select
              value={statusFilter}
              onValueChange={(value) => changeStatusFilter(value as StatusFilter)}
            >
              <SelectTrigger
                className="h-8 w-[132px] bg-[var(--control-surface)] px-3 font-sans text-tx-1 sm:h-8"
                aria-label={t('list.status_filter')}
              >
                <SelectValue />
              </SelectTrigger>
              <SelectContent align="start">
                {STATUS_FILTERS.map((status) => (
                  <SelectItem key={status} value={status} className="h-8">
                    {t(`list.status.${status}`)}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
            {/* On the line of the filters: a second line under the count made the card a row taller than what it holds. */}
            <div
              data-stream-list-status
              className="ml-auto flex items-baseline gap-x-2 whitespace-nowrap font-sans text-xs text-tx-2"
            >
              {listQuery.isSuccess && (
                <>
                  <span>{t('list.result_count', { count: filtered.length })}</span>
                  <span aria-hidden="true" className="text-tx-3">·</span>
                </>
              )}
              <span className="text-tx-3">
                {runtimeQuery.isError
                  ? t('list.stats_unavailable')
                  : t('list.updated_at', {
                      time: generatedAt
                        ? formatRelativeMicros(generatedAt, locale)
                        : '—',
                    })}
              </span>
            </div>
          </div>
        }
        state={listState}
      >
        <DataTable
          className="rounded-none border-0 bg-transparent"
          rows={pagination.pageItems}
          rowKey={(s) => s.key}
          onRowClick={openStreamDetail}
          columns={columns}
          sort={sort}
          onSortChange={setSort}
        />
        <StreamPagination {...pagination} />
      </ListPage>

      <StreamDrawer
        access={createAccess}
        open={creating}
        onClose={() => setCreating(false)}
        onCreated={() => {
          void queryClient.invalidateQueries({ queryKey: ['streams', 'list'] });
        }}
      />
    </>
  );
}

function StreamDrawer({
  access,
  open,
  onClose,
  onCreated,
}: {
  access: ActionAccess;
  open: boolean;
  onClose: () => void;
  onCreated: () => void;
}) {
  const { t } = useTranslation('streams');
  const [name, setName] = React.useState('');
  const [type, setType] = React.useState<StreamType>('logs');
  const [retention, setRetention] = React.useState('30');
  const [shards, setShards] = React.useState(4);
  const [indexFields, setIndexFields] = React.useState('service, level, trace_id');
  const [encryptedFields, setEncryptedFields] = React.useState('');
  const [description, setDescription] = React.useState('');
  const [queryable, setQueryable] = React.useState(true);
  const createMutation = useMutation({
    mutationFn: streamsApi.create,
    onSuccess: (created) => {
      toast.success(`数据流 ${created.name} 已创建`);
      onCreated();
      onClose();
    },
    onError: (err) => {
      toast.error(err instanceof Error ? err.message : String(err));
    },
  });

  React.useEffect(() => {
    if (!open) {
      setName('');
      setType('logs');
      setRetention('30');
      setShards(4);
      setIndexFields('service, level, trace_id');
      setEncryptedFields('');
      setDescription('');
      setQueryable(true);
    }
  }, [open]);

  const submit = (e: React.FormEvent) => {
    e.preventDefault();
    if (!access.allowed || !name.trim()) return;
    const indexed = indexFields
      .split(',')
      .map((item) => item.trim())
      .filter(Boolean);
    const encrypted = encryptedFields
      .split(',')
      .map((item) => item.trim())
      .filter(Boolean);
    createMutation.mutate({
      name: name.trim(),
      streamType: type,
      retentionDays: Number(retention),
      // 加密字段以密文（Utf8）落盘；显式声明 FieldDef(encrypted=true)，其余字段仍由 intake 推断。
      fields: encrypted.map((field) => ({
        name: field,
        dataType: 'utf8' as const,
        nullable: true,
        indexType: 'none' as const,
        encrypted: true,
      })),
      settings: {
        description: description.trim() || null,
        queryable,
        indexRules: indexed.map((field) => ({
          field,
          enabled: true,
          indexType: 'full_text',
        })),
      },
    });
  };

  return (
    <FormDrawer
      open={open}
      onOpenChange={(v) => !v && onClose()}
      title={t('drawer.title')}
      subtitle={t('drawer.subtitle')}
      footer={
        <FormSubmitFooter
          busy={createMutation.isPending}
          disabled={access.disabled}
          disabledReason={access.reason}
          invalid={!name.trim()}
          onCancel={onClose}
          submitLabel={t('list.create')}
          formId="stream-form"
        />
      }
    >
      <form id="stream-form" onSubmit={submit}>
        <fieldset
          disabled={access.disabled || createMutation.isPending}
          aria-disabled={access.disabled || undefined}
          className="contents disabled:cursor-not-allowed"
        >
        <FormSection title={t('drawer.identity')}>
          <FormField label={t('drawer.stream_name')} required hint={t('drawer.stream_name_hint')}>
            <FormInput
              value={name}
              onChange={(e) => setName(e.target.value)}
              placeholder={t('drawer.stream_name_placeholder')}
              required
            />
          </FormField>
          <FormField label={t('drawer.description')}>
            <FormTextarea
              value={description}
              onChange={(e) => setDescription(e.target.value)}
              rows={2}
              placeholder={t('drawer.description_placeholder')}
            />
          </FormField>
        </FormSection>

        <FormSection title={t('drawer.signal_type')} description={t('drawer.signal_type_description')}>
          <FormRadio
            value={type}
            onChange={setType}
            options={[
              { value: 'logs', label: t('drawer.types.logs.label'), hint: t('drawer.types.logs.hint') },
              { value: 'metrics', label: t('drawer.types.metrics.label'), hint: t('drawer.types.metrics.hint') },
              { value: 'traces', label: t('drawer.types.traces.label'), hint: t('drawer.types.traces.hint') },
            ]}
          />
        </FormSection>

        <FormSection title={t('drawer.storage')}>
          <FormRow>
            <FormField label={t('drawer.retention')} hint={t('drawer.retention_hint')}>
              <FormSelect value={retention} onChange={setRetention} options={['7', '14', '30', '90', '180', '365']} />
            </FormField>
            <FormField label={t('drawer.shards')} hint={t('drawer.shards_hint')}>
              <FormInput
                type="number"
                min={1}
                max={64}
                value={shards}
                onChange={(e) => setShards(Number(e.target.value))}
              />
            </FormField>
          </FormRow>
          <FormField label={t('drawer.indexed_fields')} hint={t('drawer.indexed_fields_hint')}>
            <FormInput value={indexFields} onChange={(e) => setIndexFields(e.target.value)} />
          </FormField>
          <FormField label={t('drawer.encrypted_fields')} hint={t('drawer.encrypted_fields_hint')}>
            <FormInput value={encryptedFields} onChange={(e) => setEncryptedFields(e.target.value)} />
          </FormField>
          <FormField label={t('drawer.queryable')} hint={t('drawer.queryable_hint')}>
            <Switch checked={queryable} onCheckedChange={setQueryable} />
          </FormField>
        </FormSection>
        </fieldset>
      </form>
    </FormDrawer>
  );
}
