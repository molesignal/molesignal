import { useMutation, useQueryClient } from '@tanstack/react-query';
import * as React from 'react';
import { useTranslation } from 'react-i18next';

import * as providersApi from '@/api/agent/modelProviders';
import { fromMicros, toMicros } from '@/lib/duration';
import { toApiError } from '@/lib/http';
import { useActionAccess } from '@/product/actionAccess';
import {
  FormDrawer,
  FormField,
  FormInput,
  FormRow,
  FormSection,
  FormSelect,
  FormSubmitFooter,
} from '@/shell/FormDrawer';
import { toast } from '@/shell/ui/sonner';
import { Switch } from '@/shell/ui/switch';

import { optionalAmount } from '../amount';
import { currencyLabel, currencySymbol, DEFAULT_CURRENCY } from '../money';
import { useCurrencies } from '../useCurrencies';

export type ProviderEditorTarget = providersApi.ModelProvider | 'new' | null;

interface ProviderDraft {
  provider: providersApi.ModelProviderKind;
  name: string;
  baseUrl: string;
  model: string;
  timeoutMs: string;
  maxTokens: string;
  currency: string;
  inputPrice: string;
  cachedInputPrice: string;
  outputPrice: string;
  apiKey: string;
  enabled: boolean;
}

function providerDraft(target: Exclude<ProviderEditorTarget, null>): ProviderDraft {
  if (target === 'new') {
    return {
      provider: 'openai',
      name: '',
      baseUrl: '',
      model: '',
      timeoutMs: String(providersApi.DEFAULT_TIMEOUT_MS),
      maxTokens: '',
      currency: DEFAULT_CURRENCY,
      inputPrice: '',
      cachedInputPrice: '',
      outputPrice: '',
      apiKey: '',
      enabled: true,
    };
  }
  return {
    provider: target.provider,
    name: target.name,
    baseUrl: target.baseUrl ?? '',
    model: target.defaultModel,
    timeoutMs: String(fromMicros(target.timeout, 'ms')),
    maxTokens: target.maxTokens == null ? '' : String(target.maxTokens),
    currency: target.priceCurrency || DEFAULT_CURRENCY,
    inputPrice:
      target.inputPricePerMtok == null ? '' : String(target.inputPricePerMtok),
    cachedInputPrice:
      target.cachedInputPricePerMtok == null
        ? ''
        : String(target.cachedInputPricePerMtok),
    outputPrice:
      target.outputPricePerMtok == null ? '' : String(target.outputPricePerMtok),
    apiKey: '',
    enabled: target.enabled,
  };
}

export function ModelProviderEditorDrawer({
  target,
  onClose,
}: {
  target: ProviderEditorTarget;
  onClose: () => void;
}) {
  const { t, i18n } = useTranslation('agent');
  const queryClient = useQueryClient();
  const { currencies, symbolOf } = useCurrencies();
  const manageAccess = useActionAccess({ permission: 'agent.models.manage' });
  const rotateAccess = useActionAccess({ permission: 'agent.models.rotate' });
  const currenciesAccess = useActionAccess({ permission: 'agent.usage.read' });
  const [draft, setDraft] = React.useState<ProviderDraft>(() =>
    providerDraft('new'),
  );
  const [formError, setFormError] = React.useState('');

  React.useEffect(() => {
    if (!target) return;
    setDraft(providerDraft(target));
    setFormError('');
  }, [target]);

  const save = useMutation({
    mutationFn: async ({
      id,
      input,
      apiKey,
    }: {
      id: string | null;
      input: providersApi.UpdateProviderInput;
      apiKey: string;
    }) => {
      if (!id) {
        return providersApi.create({
          ...input,
          apiKey: apiKey || undefined,
        });
      }
      // Changing a provider and replacing its key are two permissions, and a role may hold one.
      let saved = manageAccess.allowed ? await providersApi.update(id, input) : null;
      if (apiKey) saved = await providersApi.rotateKey(id, apiKey);
      return saved;
    },
    onSuccess: async (_saved, variables) => {
      await queryClient.invalidateQueries({
        queryKey: ['agent', 'model-providers'],
      });
      onClose();
      toast.success(
        t(variables.id ? 'settings.models.updated' : 'settings.models.created'),
      );
    },
    onError: (error) => toast.error(toApiError(error).message),
  });

  const submit = (event: React.FormEvent) => {
    event.preventDefault();
    if (!target || !draft.name.trim() || !draft.model.trim()) return;
    if (draft.provider === 'openai_compatible' && !draft.baseUrl.trim()) {
      setFormError(t('settings.models.base_url_required'));
      return;
    }
    const timeoutMs = Number(draft.timeoutMs);
    const maxTokens = draft.maxTokens.trim()
      ? Number(draft.maxTokens)
      : undefined;
    const inputPrice = optionalAmount(draft.inputPrice);
    const cachedInputPrice = optionalAmount(draft.cachedInputPrice);
    const outputPrice = optionalAmount(draft.outputPrice);
    if (
      !Number.isFinite(timeoutMs) ||
      timeoutMs < providersApi.MIN_TIMEOUT_MS ||
      timeoutMs > providersApi.MAX_TIMEOUT_MS ||
      (maxTokens !== undefined &&
        (!Number.isFinite(maxTokens) || maxTokens <= 0)) ||
      inputPrice === 'invalid' ||
      cachedInputPrice === 'invalid' ||
      outputPrice === 'invalid'
    ) {
      setFormError(t('settings.models.invalid_limits'));
      return;
    }
    setFormError('');
    save.mutate({
      id: target === 'new' ? null : target.id,
      input: {
        provider: draft.provider,
        name: draft.name.trim(),
        baseUrl: draft.baseUrl.trim() || undefined,
        defaultModel: draft.model.trim(),
        enabled: draft.enabled,
        timeout: toMicros(Math.round(timeoutMs), 'ms'),
        maxTokens: maxTokens === undefined ? undefined : Math.round(maxTokens),
        priceCurrency: draft.currency,
        inputPricePerMtok: inputPrice,
        cachedInputPricePerMtok: cachedInputPrice,
        outputPricePerMtok: outputPrice,
      },
      apiKey: draft.apiKey.trim(),
    });
  };

  const formId = 'agent-model-provider-editor';
  // Every price is per million tokens, in the currency chosen above them.
  const unit = t('settings.models.price_unit', {
    symbol: currencySymbol(draft.currency, symbolOf),
  });
  return (
    <FormDrawer
      open={target !== null}
      onOpenChange={(open) => {
        if (!open && !save.isPending) onClose();
      }}
      title={t(
        target === 'new' ? 'settings.models.create' : 'settings.models.edit',
      )}
      subtitle={manageAccess.reason ?? t('settings.models.editor_description')}
      width={640}
      footer={
        <FormSubmitFooter
          busy={save.isPending}
          invalid={manageAccess.disabled && !draft.apiKey.trim()}
          onCancel={onClose}
          formId={formId}
          submitLabel={t(target === 'new' ? 'common.create' : 'common.save')}
        />
      }
    >
      <form id={formId} onSubmit={submit}>
        <fieldset
          disabled={manageAccess.disabled}
          aria-disabled={manageAccess.disabled || undefined}
          className="contents"
        >
        <FormSection title={t('settings.models.sections.connection')}>
          <FormField label={t('settings.models.fields.provider')} required>
            <FormSelect
              value={draft.provider}
              disabled={manageAccess.disabled}
              disabledReason={manageAccess.reason}
              onChange={(provider) =>
                setDraft((value) => ({
                  ...value,
                  provider: provider as providersApi.ModelProviderKind,
                }))
              }
              options={[
                { value: 'openai', label: 'OpenAI' },
                { value: 'anthropic', label: 'Anthropic' },
                { value: 'openai_compatible', label: 'OpenAI-compatible' },
              ]}
            />
          </FormField>
          <FormField label={t('settings.models.fields.name')} required>
            <FormInput
              value={draft.name}
              onChange={(event) =>
                setDraft((value) => ({ ...value, name: event.target.value }))
              }
              placeholder={t('settings.models.name_placeholder')}
              autoFocus
            />
          </FormField>
          <FormField
            label={t('settings.models.fields.base_url')}
            required={draft.provider === 'openai_compatible'}
            hint={t('settings.models.base_url_hint')}
          >
            <FormInput
              type="url"
              value={draft.baseUrl}
              onChange={(event) =>
                setDraft((value) => ({
                  ...value,
                  baseUrl: event.target.value,
                }))
              }
              placeholder={t('settings.models.base_url_placeholder')}
            />
          </FormField>
          <FormField label={t('settings.models.fields.model')} required>
            <FormInput
              value={draft.model}
              onChange={(event) =>
                setDraft((value) => ({ ...value, model: event.target.value }))
              }
              placeholder={t('settings.models.model_placeholder')}
            />
          </FormField>
        </FormSection>

        <FormSection title={t('settings.models.sections.runtime')}>
          <FormRow>
            <FormField
              label={t('settings.models.fields.timeout_ms')}
              hint={t('settings.models.timeout_hint')}
              required
            >
              <FormInput
                type="number"
                min={providersApi.MIN_TIMEOUT_MS}
                max={providersApi.MAX_TIMEOUT_MS}
                value={draft.timeoutMs}
                onChange={(event) =>
                  setDraft((value) => ({
                    ...value,
                    timeoutMs: event.target.value,
                  }))
                }
              />
            </FormField>
            <FormField label={t('settings.models.fields.max_tokens')}>
              <FormInput
                type="number"
                min={1}
                value={draft.maxTokens}
                onChange={(event) =>
                  setDraft((value) => ({
                    ...value,
                    maxTokens: event.target.value,
                  }))
                }
                placeholder={t('settings.models.max_tokens_placeholder')}
              />
            </FormField>
          </FormRow>
          <SwitchRow
            label={t('settings.models.fields.enabled')}
            checked={draft.enabled}
            onCheckedChange={(enabled) =>
              setDraft((value) => ({ ...value, enabled }))
            }
          />
        </FormSection>

        <FormSection
          title={t('settings.models.sections.pricing')}
          description={t('settings.models.pricing_description')}
        >
          <FormRow>
            <FormField label={t('settings.models.fields.currency')}>
              <FormSelect
                value={draft.currency}
                disabled={manageAccess.disabled || currenciesAccess.disabled}
                disabledReason={manageAccess.reason ?? currenciesAccess.reason}
                onChange={(currency) => setDraft((value) => ({ ...value, currency }))}
                options={[
                  ...currencies.map((currency) => ({
                    value: currency.code,
                    label: currencyLabel(currency.code, i18n.language, currency.name),
                  })),
                  // The provider's currency stays shown while the list loads.
                  ...(currencies.some((currency) => currency.code === draft.currency)
                    ? []
                    : [{ value: draft.currency, label: currencyLabel(draft.currency, i18n.language) }]),
                ]}
              />
            </FormField>
          </FormRow>
          <FormRow>
            <PriceField
              label={t('settings.models.fields.input_price', { unit })}
              value={draft.inputPrice}
              placeholder={t('settings.models.price_placeholder')}
              onChange={(inputPrice) => setDraft((value) => ({ ...value, inputPrice }))}
            />
            <PriceField
              label={t('settings.models.fields.cached_input_price', { unit })}
              value={draft.cachedInputPrice}
              placeholder={t('settings.models.cached_price_placeholder')}
              onChange={(cachedInputPrice) =>
                setDraft((value) => ({ ...value, cachedInputPrice }))
              }
            />
          </FormRow>
          <FormRow>
            <PriceField
              label={t('settings.models.fields.output_price', { unit })}
              value={draft.outputPrice}
              placeholder={t('settings.models.price_placeholder')}
              onChange={(outputPrice) => setDraft((value) => ({ ...value, outputPrice }))}
            />
          </FormRow>
        </FormSection>
        </fieldset>

        {/* A new provider takes its key with it; replacing the key of one is its own permission. */}
        <FormSection
          title={t('settings.models.sections.credentials')}
          description={
            target === 'new'
              ? t('settings.models.key_create_hint')
              : (rotateAccess.reason ?? t('settings.models.key_edit_hint'))
          }
        >
          <FormField label={t('settings.models.fields.api_key')}>
            <FormInput
              type="password"
              autoComplete="new-password"
              disabled={target !== 'new' && rotateAccess.disabled}
              value={draft.apiKey}
              onChange={(event) =>
                setDraft((value) => ({ ...value, apiKey: event.target.value }))
              }
              placeholder={t('settings.models.key_placeholder')}
            />
          </FormField>
        </FormSection>
        {formError && <FormError>{formError}</FormError>}
      </form>
    </FormDrawer>
  );
}

function SwitchRow({
  label,
  checked,
  onCheckedChange,
}: {
  label: string;
  checked: boolean;
  onCheckedChange: (checked: boolean) => void;
}) {
  return (
    <div className="flex min-h-11 items-center gap-3 rounded-md border border-bd-0 bg-bg-2 px-3">
      <span className="min-w-0 flex-1 text-sm font-strong text-tx-1">{label}</span>
      <Switch
        checked={checked}
        onCheckedChange={onCheckedChange}
        aria-label={label}
      />
    </div>
  );
}

function FormError({ children }: { children: React.ReactNode }) {
  return (
    <div
      role="alert"
      className="rounded-md border border-red/35 bg-red/5 px-3 py-2 text-sm text-red-soft"
    >
      {children}
    </div>
  );
}

/** A unit price: a number of zero or more, in the currency chosen for the provider. */
function PriceField({
  label,
  value,
  placeholder,
  onChange,
}: {
  label: string;
  value: string;
  placeholder: string;
  onChange: (value: string) => void;
}) {
  return (
    <FormField label={label}>
      <FormInput
        type="number"
        min={0}
        step="any"
        inputMode="decimal"
        value={value}
        onChange={(event) => onChange(event.target.value)}
        placeholder={placeholder}
      />
    </FormField>
  );
}
