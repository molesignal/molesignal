import { useTranslation } from 'react-i18next';

import type { JiraSettings } from '@/api/tickets';
import { FormField, FormInput, FormRadio, FormSection } from '@/shell/FormDrawer';

import { type SystemFieldsProps, words } from './connectorFields';

export const JIRA: JiraSettings = {
  siteUrl: 'https://',
  deployment: 'cloud',
  email: '',
  projectKey: '',
  issueType: 'Incident',
  priorities: { critical: 'Highest', error: 'High', warning: 'Medium', info: 'Low' },
  labels: [],
  resolveTransition: '',
};

/** Where a Jira connector makes issues, how it signs in, and how it finishes them. */
export function JiraFields({ value, onChange, secretField, priorityFields }: SystemFieldsProps<JiraSettings>) {
  const { t } = useTranslation('alerts');

  return (
    <FormSection title={t('tickets.drawer.jira')}>
      <FormField label={t('tickets.drawer.site_url')} required>
        <FormInput
          value={value.siteUrl}
          onChange={(event) => onChange({ ...value, siteUrl: event.target.value })}
          placeholder="https://acme.atlassian.net"
        />
      </FormField>
      <FormRadio
        value={value.deployment}
        onChange={(deployment) => onChange({ ...value, deployment })}
        options={[
          { value: 'cloud', label: t('tickets.drawer.cloud') },
          { value: 'data_center', label: t('tickets.drawer.data_center') },
        ]}
      />
      {value.deployment === 'cloud' && (
        <FormField label={t('tickets.drawer.email')} required>
          <FormInput value={value.email} onChange={(event) => onChange({ ...value, email: event.target.value })} />
        </FormField>
      )}
      {secretField('apiToken', value.deployment === 'cloud' ? t('tickets.drawer.api_token') : t('tickets.drawer.pat'))}
      <div className="grid grid-cols-2 gap-2">
        <FormField label={t('tickets.drawer.project_key')} required>
          <FormInput value={value.projectKey} onChange={(event) => onChange({ ...value, projectKey: event.target.value })} />
        </FormField>
        <FormField label={t('tickets.drawer.issue_type')} required>
          <FormInput value={value.issueType} onChange={(event) => onChange({ ...value, issueType: event.target.value })} />
        </FormField>
      </div>
      <FormField label={t('tickets.drawer.priorities')} hint={t('tickets.drawer.priorities_hint')}>
        {priorityFields(value.priorities, (priorities) => onChange({ ...value, priorities }))}
      </FormField>
      <FormField label={t('tickets.drawer.labels')}>
        <FormInput
          value={value.labels.join(', ')}
          onChange={(event) => onChange({ ...value, labels: words(event.target.value) })}
          placeholder="incident, on-call"
        />
      </FormField>
      <FormField label={t('tickets.drawer.resolve_transition')} hint={t('tickets.drawer.resolve_transition_hint')}>
        <FormInput
          value={value.resolveTransition}
          onChange={(event) => onChange({ ...value, resolveTransition: event.target.value })}
        />
      </FormField>
      {secretField('webhookSecret', t('tickets.drawer.webhook_secret'), t('tickets.drawer.webhook_secret_hint'))}
    </FormSection>
  );
}
