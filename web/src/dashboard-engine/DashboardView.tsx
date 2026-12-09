import { useMutation, useQuery } from '@tanstack/react-query';
import {
  ChevronDown,
  Copy,
  Download,
  Ellipsis,
  Info,
  Maximize2,
  Pencil,
  RefreshCw,
  Share2,
} from 'lucide-react';
import * as React from 'react';
import { useTranslation } from 'react-i18next';
import { useNavigate, useParams, useSearchParams } from 'react-router-dom';

import * as dashboardsApi from '@/api/dashboards';
import * as foldersApi from '@/api/folders';
import { toLocale } from '@/i18n/locales';
import { toApiError } from '@/lib/http';
import {
  restrictActionAccess,
  useActionAccess,
} from '@/product/actionAccess';
import { type ProductStateProps } from '@/product/states';
import { DetailPage } from '@/product/templates';
import { isReportRender } from '@/report-render/mode';
import { ResourceShareDialog } from '@/sharing/ResourceShareDialog';
import { ChromeButton, TimeRangeChip } from '@/shell/chrome';
import { FormDrawer } from '@/shell/FormDrawer';
import { cn } from '@/shell/lib/cn';
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuRadioGroup,
  DropdownMenuRadioItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from '@/shell/ui/dropdown-menu';
import { toast } from '@/shell/ui/sonner';
import { setFullscreenDashboard } from '@/shell/wallboard';
import { useAuthStore } from '@/stores/auth';
import { formatTimeAmount, SUFFIX_UNITS } from '@/time/units';

import { copiedModel } from './copiedModel';
import { DashboardRenderer } from './DashboardRenderer';
import { isDashboardEngineEnabled } from './featureFlag';
import { flattenElements, serializeDashboardDefinition } from './model';
import { isBuiltinModel, useOpeningWindow } from './openingWindow';
import {
  parseIntervalMilliseconds,
  type DashboardRefreshCadence,
} from './refresh/policy';
import { DashboardReport } from './report/DashboardReport';
import type { DashboardDefinition } from './schema';
import { useDashboardDefinition } from './useDashboardDefinition';
import { addressWithVariables, variablesInAddress } from './variableAddress';
import type { DashboardVariableValues } from './variables';

/**
 * A dashboard at its own address: the page a person works in, or, when the
 * report renderer asks for it, the dashboard alone on a document to print.
 */
export function DashboardView() {
  const [searchParams] = useSearchParams();

  return isReportRender(searchParams) ? <DashboardReport /> : <DashboardScreen />;
}

function DashboardScreen() {
  const { t, i18n } = useTranslation('dashboards');
  const { id } = useParams<{ id: string }>();
  const nav = useNavigate();
  const [searchParams, setSearchParams] = useSearchParams();
  const orgId = useAuthStore((state) => state.ctx?.orgId ?? '');
  const shareAccess = useActionAccess({ permission: 'dashboards.share' });
  const editPermission = useActionAccess({ permission: 'dashboards.edit' });
  const [detailsOpen, setDetailsOpen] = React.useState(false);
  const [shareOpen, setShareOpen] = React.useState(false);
  const [refreshNonce, setRefreshNonce] = React.useState(0);
  const [refreshing, setRefreshing] = React.useState(false);
  const [refreshSelection, setRefreshSelection] = React.useState('off');
  const {
    query: dashboardQuery,
    definition,
    modelError,
  } = useDashboardDefinition(id);
  const foldersQuery = useQuery({
    queryKey: ['folders', 'list'],
    queryFn: foldersApi.list,
  });
  useOpeningWindow(
    definition && isBuiltinModel(dashboardQuery.data?.model) ? definition.uid : undefined,
    definition?.timeSettings,
    searchParams,
  );
  // The variables a person has chosen are in the address, so the page can be sent to someone else
  // or linked to with an application already chosen. The address is read by its text, so a change
  // of the time range in it does not read as a change of the variables.
  const variableText = definition
    ? addressWithVariables(
        new URLSearchParams(),
        definition.variables,
        variablesInAddress(searchParams, definition.variables),
      ).toString()
    : '';
  const variableValues = React.useMemo(
    () =>
      definition
        ? variablesInAddress(new URLSearchParams(variableText), definition.variables)
        : undefined,
    [definition, variableText],
  );
  const rememberVariables = React.useCallback(
    (values: DashboardVariableValues) => {
      if (!definition) return;
      setSearchParams(
        (current) => addressWithVariables(current, definition.variables, values),
        { replace: true },
      );
    },
    [definition, setSearchParams],
  );
  // A dashboard that cannot be changed is copied to be: the copy is the person's own.
  const createPermission = useActionAccess({ permission: 'dashboards.create' });
  const copyDashboard = useMutation({
    mutationFn: () =>
      dashboardsApi.create(
        copiedModel(
          dashboardQuery.data?.model ?? {},
          t('list.copy_name', { title: definition?.title ?? '' }),
        ),
        definition?.folderId,
      ),
    onSuccess: (copy) => {
      toast.success(t('list.toast.copied', { title: copy.title }));
      nav(`/dashboards/${copy.id}`);
    },
    onError: (error: unknown) => toast.error(toApiError(error).message),
  });
  const editAccess = restrictActionAccess(
    editPermission,
    Boolean(definition?.editable),
    t('detail.read_only', { defaultValue: 'This dashboard is read-only.' }),
  );
  React.useEffect(() => {
    if (!definition) return;
    setRefreshSelection(refreshSettingValue(definition.refreshSettings));
  }, [definition]);
  const refreshInterval: DashboardRefreshCadence =
    refreshSelection === 'live'
      ? 'auto'
      : parseIntervalMilliseconds(refreshSelection);
  const folderName = definition?.folderId
    ? foldersQuery.data?.find((folder) => folder.id === definition.folderId)
        ?.name ?? definition.folderId
    : t('list.default_folder');
  const panelCount = definition
    ? flattenElements(definition.elements).filter(
        (element) => element.kind === 'panel',
      ).length
    : 0;
  const state: ProductStateProps | null = dashboardQuery.isLoading
    ? { variant: 'loading' }
    : dashboardQuery.isError
      ? { variant: 'error', error: dashboardQuery.error }
      : modelError
        ? { variant: 'error', error: modelError }
      : !definition
        ? { variant: 'empty', title: t('detail.not_found') }
        : null;

  const exportDashboard = () => {
    if (!definition) return;
    const blob = new Blob([serializeDashboardDefinition(definition)], {
      type: 'application/json',
    });
    const url = URL.createObjectURL(blob);
    const anchor = document.createElement('a');
    anchor.href = url;
    anchor.download = `${safeFilename(definition.title)}.json`;
    anchor.click();
    URL.revokeObjectURL(url);
  };

  if (!isDashboardEngineEnabled()) {
    return (
      <DetailPage
        title={definition?.title ?? t('detail.breadcrumb')}
        backTo="/dashboards"
        breadcrumbs={null}
      >
        <div className="grid min-h-[55vh] place-items-center rounded-md border border-dashed border-bd-1 bg-bg-1 p-8 font-sans text-sm text-tx-2">
          {t('detail.engine_disabled')}
        </div>
      </DetailPage>
    );
  }

  return (
    <>
      <DetailPage
        title={definition?.title ?? t('detail.breadcrumb')}
        subtitle={
          definition
            ? t('detail.summary', {
                folder: folderName,
                panels: t(
                  panelCount === 1
                    ? 'list.labels.panel_one'
                    : 'list.labels.panel_other',
                  { count: panelCount },
                ),
                updated: formatUpdated(definition.updatedAt),
              })
            : undefined
        }
        breadcrumbs={null}
        backTo="/dashboards"
        state={state}
        toolbar={
          definition ? (
            <>
              {!definition.timeSettings.hideTimePicker && <TimeRangeChip className="border-0 bg-bg-2 hover:bg-bg-3 focus-visible:bg-bg-3" />}
              {/* Refresh now and how often, one control: raised as the buttons beside it, and its two
                  halves answer the pointer in their words alone, so it never reads as two pieces. */}
              <div className="flex h-9 items-center overflow-hidden rounded-md bg-[var(--raised-surface)] text-tx-1 transition-shadow duration-fast [box-shadow:var(--shadow-raised)] hover:[box-shadow:var(--shadow-raised-hover)]">
                <button
                  type="button"
                  aria-label={t('detail.refresh')}
                  title={t('detail.refresh')}
                  onClick={() => {
                    setRefreshNonce((value) => value + 1);
                    toast.success(t('detail.refreshed'));
                  }}
                  className="grid h-full w-9 place-items-center text-tx-2 transition-colors hover:text-tx-0"
                >
                  <RefreshCw
                    className={cn(
                      'h-4 w-4',
                      refreshing && 'animate-spin',
                    )}
                  />
                </button>
                <DropdownMenu>
                  <DropdownMenuTrigger asChild>
                    <button
                      type="button"
                      aria-label={t('detail.refresh_menu')}
                      title={t('detail.refresh_menu')}
                      className="flex h-full min-w-[4.75rem] items-center justify-between gap-2 pl-1 pr-3 font-sans text-sm font-strong text-tx-1 transition-colors hover:text-tx-0 data-[state=open]:text-tx-0"
                    >
                      <span>
                        {formatRefreshSetting(
                          refreshSelection,
                          i18n.resolvedLanguage ?? i18n.language,
                          t('detail.refresh_off'),
                          t('detail.refresh_live'),
                        )}
                      </span>
                      <ChevronDown className="h-3.5 w-3.5" />
                    </button>
                  </DropdownMenuTrigger>
                  <DropdownMenuContent align="end" className="min-w-44">
                    <DropdownMenuRadioGroup
                      value={refreshSelection}
                      onValueChange={setRefreshSelection}
                    >
                      <DropdownMenuRadioItem value="off">
                        {t('detail.refresh_off')}
                      </DropdownMenuRadioItem>
                      <DropdownMenuRadioItem value="live">
                        {t('detail.refresh_live')}
                      </DropdownMenuRadioItem>
                      {definition.refreshSettings.allowedIntervals
                        .filter((value) => value !== 'off')
                        .map((value) => (
                          <DropdownMenuRadioItem key={value} value={value}>
                            {formatRefreshSetting(
                              value,
                              i18n.resolvedLanguage ?? i18n.language,
                              t('detail.refresh_off'),
                              t('detail.refresh_live'),
                            )}
                          </DropdownMenuRadioItem>
                        ))}
                    </DropdownMenuRadioGroup>
                  </DropdownMenuContent>
                </DropdownMenu>
              </div>
              <ChromeButton
                className="border-0 disabled:border-0 focus-visible:bg-bg-3"
                disabled={shareAccess.disabled}
                disabledReason={shareAccess.reason}
                onClick={() => setShareOpen(true)}
              >
                <Share2 className="h-3 w-3" />
                {t('actions.share')}
              </ChromeButton>
              <DropdownMenu>
                <DropdownMenuTrigger asChild>
                  <ChromeButton
                    className="border-0 disabled:border-0 focus-visible:bg-bg-3"
                    aria-label={t('detail.more')}
                    title={t('detail.more')}
                  >
                    <Ellipsis className="h-4 w-4" />
                  </ChromeButton>
                </DropdownMenuTrigger>
                {/* Reading the dashboard is what the page is for; what is done to it (edit, copy,
                    put on the wall, look it up, take it away) waits in one menu. */}
                <DropdownMenuContent align="end" className="min-w-44">
                  <DropdownMenuItem
                    disabled={editAccess.disabled}
                    disabledReason={editAccess.reason}
                    onSelect={() => nav(`/dashboards/${definition.id}/edit`)}
                  >
                    <Pencil className="h-3.5 w-3.5" /> {t('actions.edit')}
                  </DropdownMenuItem>
                  {!definition.editable && (
                    <DropdownMenuItem
                      disabled={createPermission.disabled || copyDashboard.isPending}
                      disabledReason={createPermission.reason}
                      onSelect={() => copyDashboard.mutate()}
                    >
                      <Copy className="h-3.5 w-3.5" /> {t('list.actions.copy')}
                    </DropdownMenuItem>
                  )}
                  <DropdownMenuItem
                    onSelect={() => {
                      if (!orgId || !definition.id) return;
                      setFullscreenDashboard(orgId, {
                        dashboardId: definition.id,
                        title: definition.title,
                        setAt: Date.now(),
                      });
                      toast.success(t('detail.fullscreen_saved', { title: definition.title }));
                    }}
                  >
                    <Maximize2 className="h-3.5 w-3.5" /> {t('actions.set_fullscreen')}
                  </DropdownMenuItem>
                  <DropdownMenuSeparator />
                  <DropdownMenuItem onSelect={() => setDetailsOpen(true)}>
                    <Info className="h-3.5 w-3.5" /> {t('detail.open_details')}
                  </DropdownMenuItem>
                  <DropdownMenuItem onSelect={exportDashboard}>
                    <Download className="h-3.5 w-3.5" /> {t('list.actions.export')}
                  </DropdownMenuItem>
                </DropdownMenuContent>
              </DropdownMenu>
            </>
          ) : null
        }
      >
        {definition && (
          <DashboardRenderer
            dashboard={definition}
            orgId={orgId}
            refreshNonce={refreshNonce}
            refreshIntervalOverride={refreshInterval}
            onRefreshStateChange={setRefreshing}
            {...(variableValues ? { variableValues } : {})}
            onVariablesChange={rememberVariables}
            {...(editAccess.allowed
              ? {
                  onEditPanel: (panelId: string) =>
                    nav(`/dashboards/${definition.id}/edit?panel=${panelId}`),
                }
              : {})}
          />
        )}
      </DetailPage>
      {definition && (
        <FormDrawer
          open={detailsOpen}
          onOpenChange={setDetailsOpen}
          title={t('detail.details_title')}
          subtitle={definition.title}
          width={480}
        >
          <dl className="divide-y divide-bd-0 border-y border-bd-0">
            {[
              [t('detail.metadata.folder'), folderName],
              [t('detail.metadata.panels'), String(panelCount)],
              [
                t('detail.metadata.elements'),
                String(flattenElements(definition.elements).length),
              ],
              [t('detail.metadata.schema'), String(definition.schemaVersion)],
              [t('detail.metadata.updated'), formatUpdated(definition.updatedAt)],
              [t('detail.metadata.owner'), definition.updatedBy],
              [t('detail.metadata.dashboard_id'), definition.id],
              [t('detail.metadata.uid'), definition.uid],
            ].map(([label, value]) => (
              <div
                key={label}
                className="grid grid-cols-[132px_minmax(0,1fr)] gap-4 py-3 font-sans text-sm"
              >
                <dt className="text-tx-3">{label}</dt>
                <dd className="min-w-0 break-all font-mono text-xs text-tx-0">
                  {value}
                </dd>
              </div>
            ))}
          </dl>
        </FormDrawer>
      )}
      {definition && (
        <ResourceShareDialog
          open={shareOpen}
          onOpenChange={setShareOpen}
          resourceType="dashboard"
          resourceId={definition.id}
          title={definition.title}
          resourceTags={definition.tags}
          variableNames={definition.variables.map((variable) => variable.name)}
        />
      )}
    </>
  );
}

function safeFilename(value: string): string {
  return value.replace(/[^\p{L}\p{N}._-]+/gu, '-') || 'dashboard';
}

function formatUpdated(value: string): string {
  const date = new Date(value);
  return Number.isNaN(date.getTime()) ? value : date.toLocaleString();
}

function refreshSettingValue(
  settings: DashboardDefinition['refreshSettings'],
): string {
  if (!settings.enabled || settings.mode === 'off') return 'off';
  if (settings.mode === 'live') return 'live';
  return settings.defaultInterval || 'off';
}

function formatRefreshSetting(
  value: string,
  language: string,
  offLabel: string,
  liveLabel: string,
): string {
  if (value === 'off') return offLabel;
  if (value === 'live') return liveLabel;
  const locale = toLocale(language);
  if (locale === 'en-us') return value;
  const match = /^(\d+)(ms|s|m|h|d)$/.exec(value);
  if (!match) return value;
  if (locale !== 'zh-cn') {
    return formatTimeAmount(Number(match[1]), SUFFIX_UNITS[match[2] ?? 's'] ?? 'second', language);
  }
  const unit = ({
    ms: '毫秒',
    s: '秒',
    m: '分钟',
    h: '小时',
    d: '天',
  } as Record<string, string>)[match[2] ?? ''];
  return `${match[1]} ${unit}`;
}
