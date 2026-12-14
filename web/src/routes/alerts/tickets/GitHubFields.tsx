import { useTranslation } from 'react-i18next';

import type { GitHubSettings } from '@/api/tickets';
import { FormField, FormInput, FormSection } from '@/shell/FormDrawer';

import { type SystemFieldsProps, words } from './connectorFields';

export const GITHUB: GitHubSettings = {
  apiUrl: 'https://api.github.com',
  owner: '',
  repo: '',
  labels: ['incident'],
  priorities: {},
  assignees: [],
};

/** Which repository a GitHub connector opens issues in, with which labels and assignees. */
export function GitHubFields({ value, onChange, secretField, priorityFields }: SystemFieldsProps<GitHubSettings>) {
  const { t } = useTranslation('alerts');

  return (
    <FormSection title={t('tickets.drawer.github')}>
      <FormField label={t('tickets.drawer.api_url')} hint={t('tickets.drawer.api_url_hint')} required>
        <FormInput value={value.apiUrl} onChange={(event) => onChange({ ...value, apiUrl: event.target.value })} />
      </FormField>
      <div className="grid grid-cols-2 gap-2">
        <FormField label={t('tickets.drawer.owner')} required>
          <FormInput
            value={value.owner}
            onChange={(event) => onChange({ ...value, owner: event.target.value })}
            placeholder="acme"
          />
        </FormField>
        <FormField label={t('tickets.drawer.repo')} required>
          <FormInput value={value.repo} onChange={(event) => onChange({ ...value, repo: event.target.value })} placeholder="ops" />
        </FormField>
      </div>
      {secretField('apiToken', t('tickets.drawer.access_token'), t('tickets.drawer.github_token_hint'))}
      <FormField label={t('tickets.drawer.labels')} hint={t('tickets.drawer.labels_hint_created')}>
        <FormInput
          value={value.labels.join(', ')}
          onChange={(event) => onChange({ ...value, labels: words(event.target.value) })}
          placeholder="incident, on-call"
        />
      </FormField>
      <FormField label={t('tickets.drawer.priorities')} hint={t('tickets.drawer.priorities_hint_labels')}>
        {priorityFields(value.priorities, (priorities) => onChange({ ...value, priorities }))}
      </FormField>
      <FormField label={t('tickets.drawer.assignees')} hint={t('tickets.drawer.assignees_hint')}>
        <FormInput
          value={value.assignees.join(', ')}
          onChange={(event) => onChange({ ...value, assignees: words(event.target.value) })}
        />
      </FormField>
    </FormSection>
  );
}
