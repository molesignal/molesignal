import { useQuery } from '@tanstack/react-query';
import { useTranslation } from 'react-i18next';

import * as ticketsApi from '@/api/tickets';
import type { MeegleSettings, MeegleSite } from '@/api/tickets';
import { CopyableValue, ReadOnlyValue } from '@/routes/settings/_atoms';
import { uiLabelClass } from '@/shell/chrome';
import { FormField, FormInput, FormSection, FormSelect } from '@/shell/FormDrawer';

import { type SystemFieldsProps, words } from './connectorFields';

export const MEEGLE: MeegleSettings = {
  site: 'feishu',
  pluginId: '',
  userKey: '',
  projectKey: '',
  workItemTypeKey: 'issue',
  priorityField: '',
  priorities: {},
  resolveTransitionId: null,
  resolveNodeId: '',
  doneStates: [],
};

/** Where a Meegle connector makes work items, as whom, and how it finishes them. */
export function MeegleFields({ value, onChange, secretField, priorityFields }: SystemFieldsProps<MeegleSettings>) {
  const { t } = useTranslation('alerts');
  const sites = useQuery({ queryKey: ['ticket-sites'], queryFn: ticketsApi.listSites, staleTime: Infinity });
  const siteAddress = sites.data?.meegle.find((site) => site.key === value.site)?.url;

  return (
    <FormSection title={t('tickets.drawer.meegle')}>
      <div className="grid grid-cols-2 gap-2">
        <FormField label={t('tickets.drawer.platform')}>
          <FormSelect
            value={value.site}
            onChange={(site) => onChange({ ...value, site: site as MeegleSite })}
            options={(['feishu', 'lark'] as const).map((site) => ({ value: site, label: t(`tickets.sites.${site}`) }))}
          />
        </FormField>
        {/* The platform's address: shown so it can be copied (to allow it through a firewall), not edited. */}
        <div data-meegle-address className="flex min-w-0 flex-col gap-1.5">
          <span className={uiLabelClass}>{t('tickets.drawer.base_url')}</span>
          {siteAddress ? (
            <CopyableValue value={siteAddress} copyLabel={t('tickets.copy_address')} copiedLabel={t('tickets.address_copied')} />
          ) : (
            <ReadOnlyValue value="—" muted />
          )}
        </div>
      </div>
      <div className="grid grid-cols-2 gap-2">
        <FormField label={t('tickets.drawer.plugin_id')} required>
          <FormInput value={value.pluginId} onChange={(event) => onChange({ ...value, pluginId: event.target.value })} />
        </FormField>
        {secretField('pluginSecret', t('tickets.drawer.plugin_secret'))}
        <FormField label={t('tickets.drawer.user_key')} hint={t('tickets.drawer.user_key_hint')} required>
          <FormInput value={value.userKey} onChange={(event) => onChange({ ...value, userKey: event.target.value })} />
        </FormField>
        <FormField label={t('tickets.drawer.project_key_meegle')} required>
          <FormInput value={value.projectKey} onChange={(event) => onChange({ ...value, projectKey: event.target.value })} />
        </FormField>
        <FormField label={t('tickets.drawer.work_item_type')} required>
          <FormInput
            value={value.workItemTypeKey}
            onChange={(event) => onChange({ ...value, workItemTypeKey: event.target.value })}
          />
        </FormField>
        <FormField label={t('tickets.drawer.priority_field')}>
          <FormInput
            value={value.priorityField}
            onChange={(event) => onChange({ ...value, priorityField: event.target.value })}
            placeholder="priority"
          />
        </FormField>
      </div>
      {value.priorityField.trim() && (
        <FormField label={t('tickets.drawer.priorities')} hint={t('tickets.drawer.priorities_hint_meegle')}>
          {priorityFields(value.priorities, (priorities) => onChange({ ...value, priorities }))}
        </FormField>
      )}
      <div className="grid grid-cols-2 gap-2">
        <FormField label={t('tickets.drawer.resolve_transition_id')} hint={t('tickets.drawer.resolve_transition_id_hint')}>
          <FormInput
            type="number"
            value={value.resolveTransitionId ?? ''}
            onChange={(event) =>
              onChange({ ...value, resolveTransitionId: event.target.value ? Number(event.target.value) : null })
            }
          />
        </FormField>
        <FormField label={t('tickets.drawer.resolve_node_id')} hint={t('tickets.drawer.resolve_node_id_hint')}>
          <FormInput value={value.resolveNodeId} onChange={(event) => onChange({ ...value, resolveNodeId: event.target.value })} />
        </FormField>
      </div>
      <FormField label={t('tickets.drawer.done_states')} hint={t('tickets.drawer.done_states_hint')}>
        <FormInput
          value={value.doneStates.join(', ')}
          onChange={(event) => onChange({ ...value, doneStates: words(event.target.value) })}
          placeholder="CLOSED, RESOLVED"
        />
      </FormField>
    </FormSection>
  );
}
