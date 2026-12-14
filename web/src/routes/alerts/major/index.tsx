import { useQuery } from '@tanstack/react-query';
import { Settings2 } from 'lucide-react';
import * as React from 'react';
import { useTranslation } from 'react-i18next';

import * as notifyApi from '@/api/notify';
import * as responseApi from '@/api/response';
import { useActionAccess } from '@/product/actionAccess';
import type { ProductStateProps } from '@/product/states';
import { ChromeButton } from '@/shell/chrome';
import { useUsers } from '@/shell/useUsers';

import { ModulePage } from '../Frame';
import { ResponseSettingsDrawer } from './ResponseSettingsDrawer';

/** One line of the settings: what it is, and how it is set now. */
function Row({ label, value, testId }: { label: string; value: React.ReactNode; testId: string }) {
  return (
    <div data-major-setting={testId} className="grid grid-cols-[180px_minmax(0,1fr)] gap-3 bg-[var(--functional-surface)] px-[12px] py-[10px] font-sans">
      <dt className="text-xs text-tx-2">{label}</dt>
      <dd className="min-w-0 text-sm text-tx-0">{value}</dd>
    </div>
  );
}

/**
 * How major incidents are run: which connector makes the war room, how the meeting is held, the
 * checklist, who hears updates, and which incidents are major from the start. Read here, changed in
 * the editor beside it.
 */
export function IncidentsMajor() {
  const { t } = useTranslation('alerts');
  const { nameOf } = useUsers();
  const manageAccess = useActionAccess({ permission: 'incidents.response.manage' });
  const [editing, setEditing] = React.useState(false);
  const settings = useQuery({ queryKey: ['response-settings'], queryFn: responseApi.settings });
  const connectors = useQuery({ queryKey: ['notify', 'connectors'], queryFn: () => notifyApi.listConnectors(), retry: false });
  const current = settings.data;
  const room = (connectors.data ?? []).find((connector) => connector.id === current?.warRoomConnectorId);
  const none = <span className="text-tx-3">{t('major.page.none')}</span>;

  const state: ProductStateProps | null = settings.isLoading
    ? { variant: 'loading' }
    : settings.isError
      ? { variant: 'error', error: settings.error }
      : null;

  return (
    <>
      <ModulePage
        action={
          <ChromeButton disabled={manageAccess.disabled} disabledReason={manageAccess.reason} onClick={() => setEditing(true)}>
            <Settings2 className="h-4 w-4" />
            {t('major.page.edit')}
          </ChromeButton>
        }
        state={state}
        contentSurface={false}
      >
        {current && (
          <dl data-major-settings className="flex flex-col gap-px">
            <Row
              testId="war-room"
              label={t('major.settings.connector')}
              value={
                current.warRoomConnectorId
                  ? `${room?.name ?? current.warRoomConnectorId}${room ? ` · ${t(`major.platforms.${room.connectorType}`, { defaultValue: room.connectorType })}` : ''}`
                  : none
              }
            />
            <Row testId="meeting" label={t('major.settings.meeting')} value={t(`major.settings.meetings.${current.meeting}`)} />
            <Row
              testId="checklist"
              label={t('major.settings.checklist')}
              value={current.checklist.length > 0 ? t('major.page.tasks', { count: current.checklist.length }) : none}
            />
            <Row
              testId="stakeholders"
              label={t('major.settings.stakeholders')}
              value={current.stakeholderIds.length > 0 ? current.stakeholderIds.map(nameOf).join(', ') : none}
            />
            <Row
              testId="auto"
              label={t('major.settings.auto')}
              value={current.auto.enabled ? t('major.page.auto_on') : t('major.page.auto_off')}
            />
          </dl>
        )}
      </ModulePage>
      <ResponseSettingsDrawer open={editing} onClose={() => setEditing(false)} />
    </>
  );
}
