import { useTranslation } from 'react-i18next';

import type { LinearSettings } from '@/api/tickets';
import { FormField, FormInput, FormSection } from '@/shell/FormDrawer';

import { type SystemFieldsProps, words } from './connectorFields';

export const LINEAR: LinearSettings = {
  teamKey: '',
  labels: [],
  priorities: { critical: '1', error: '2', warning: '3', info: '4' },
  resolveState: '',
};

/** Which team a Linear connector makes issues in, how incident importance maps to Linear's priority, and where resolved ones go. */
export function LinearFields({ value, onChange, secretField, priorityFields }: SystemFieldsProps<LinearSettings>) {
  const { t } = useTranslation('alerts');

  return (
    <FormSection title={t('tickets.drawer.linear')}>
      <div className="grid grid-cols-2 gap-2">
        <FormField label={t('tickets.drawer.team_key')} hint={t('tickets.drawer.team_key_hint')} required>
          <FormInput
            className="font-mono"
            value={value.teamKey}
            onChange={(event) => onChange({ ...value, teamKey: event.target.value })}
            placeholder="OPS"
          />
        </FormField>
        {secretField('apiKey', t('tickets.drawer.api_key'), t('tickets.drawer.linear_api_key_hint'))}
      </div>
      <FormField label={t('tickets.drawer.labels')} hint={t('tickets.drawer.labels_hint_linear')}>
        <FormInput
          value={value.labels.join(', ')}
          onChange={(event) => onChange({ ...value, labels: words(event.target.value) })}
          placeholder="Incident"
        />
      </FormField>
      <FormField label={t('tickets.drawer.priorities')} hint={t('tickets.drawer.priorities_hint_linear')}>
        {priorityFields(value.priorities, (priorities) => onChange({ ...value, priorities }))}
      </FormField>
      <FormField label={t('tickets.drawer.resolve_state_linear')} hint={t('tickets.drawer.resolve_state_linear_hint')}>
        <FormInput
          value={value.resolveState}
          onChange={(event) => onChange({ ...value, resolveState: event.target.value })}
          placeholder="Done"
        />
      </FormField>
    </FormSection>
  );
}
