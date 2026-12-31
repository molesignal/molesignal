import type {
  AgentProfile,
  AgentProfileInput,
  NetworkAccess,
  RegisteredTool,
} from '@/api/agent';
import { fromMicros, toMicros } from '@/lib/duration';

import { parseDelimitedList } from '../../editorModel';
import { optionalAmount } from '../amount';

/** Bounds the backend enforces on a profile's run limits. */
export const MAX_INVESTIGATION_MINUTES = 120;
export const MAX_TEMPERATURE = 2;

export type ProfileEditorSection =
  | 'profile'
  | 'tools'
  | 'data'
  | 'network'
  | 'approvals';

export type ProfileEditorTarget = {
  profile: AgentProfile | 'new';
  section: ProfileEditorSection;
} | null;

export type ProfileEditorPane =
  | 'identity'
  | 'tools'
  | 'data'
  | 'network'
  | 'limits'
  | 'approvals';

export const PROFILE_EDITOR_PANES: readonly ProfileEditorPane[] = [
  'identity',
  'tools',
  'data',
  'network',
  'limits',
  'approvals',
];

export interface ProfileDraft {
  name: string;
  description: string;
  providerId: string;
  model: string;
  allowedTools: string[];
  environments: string[];
  services: string[];
  streams: string[];
  networkAccess: NetworkAccess;
  maxContextTokens: string;
  maxInvestigationMinutes: string;
  maxToolCalls: string;
  /** Empty keeps Mole Agent's default temperature. */
  temperature: string;
  /** Chats using the profile may pick Bypass permissions. */
  allowBypassPermissions: boolean;
  l0Policy: string;
  l1Policy: string;
  l2Policy: string;
  l3Policy: string;
  isDefault: boolean;
  enabled: boolean;
}

export function toolsAvailableToAgentProfiles<
  T extends Pick<RegisteredTool, 'availableToAgent'>,
>(tools: readonly T[]): T[] {
  return tools.filter((tool) => tool.availableToAgent);
}

export function profileEditorPane(
  section: ProfileEditorSection,
): ProfileEditorPane {
  return section === 'profile' ? 'identity' : section;
}

export function profileEditorPanes(
  section: ProfileEditorSection,
): readonly ProfileEditorPane[] {
  return section === 'profile'
    ? PROFILE_EDITOR_PANES
    : [profileEditorPane(section)];
}

export function createProfileDraft(
  target: AgentProfile | 'new',
  existingCount: number,
  toolNames: string[],
): ProfileDraft {
  if (target === 'new') {
    return {
      name: '',
      description: '',
      providerId: '',
      model: '',
      allowedTools: toolNames,
      environments: ['development', 'staging', 'production'],
      services: [],
      streams: [],
      networkAccess: 'blocked',
      maxContextTokens: '32000',
      maxInvestigationMinutes: '30',
      maxToolCalls: '32',
      temperature: '',
      allowBypassPermissions: false,
      l0Policy: 'automatic',
      l1Policy: 'automatic',
      l2Policy: 'approval',
      l3Policy: 'two_person_approval',
      isDefault: existingCount === 0,
      enabled: true,
    };
  }

  return {
    name: target.name,
    description: target.description,
    providerId: target.modelProviderId ?? '',
    model: target.model ?? '',
    allowedTools: target.allowedTools.filter((tool) =>
      toolNames.includes(tool),
    ),
    environments: profileScopeValues(target, 'environments'),
    services: profileScopeValues(target, 'services'),
    streams: profileScopeValues(target, 'streams'),
    networkAccess: target.networkAccess,
    maxContextTokens: String(target.maxContextTokens),
    maxInvestigationMinutes: String(
      Math.max(1, Math.round(fromMicros(target.maxInvestigationTime, 'min'))),
    ),
    maxToolCalls: String(target.maxToolCalls),
    temperature: target.temperature == null ? '' : String(target.temperature),
    allowBypassPermissions: target.allowBypassPermissions ?? false,
    l0Policy: String(target.riskPolicy.l0 ?? 'automatic'),
    l1Policy: String(target.riskPolicy.l1 ?? 'automatic'),
    l2Policy: String(target.riskPolicy.l2 ?? 'approval'),
    l3Policy: String(target.riskPolicy.l3 ?? 'two_person_approval'),
    isDefault: target.isDefault,
    enabled: target.enabled,
  };
}

export function profileInputFromDraft(
  draft: ProfileDraft,
  defaultDescription: string,
): AgentProfileInput | null {
  const maxContextTokens = Number(draft.maxContextTokens);
  const maxInvestigationMinutes = Number(draft.maxInvestigationMinutes);
  const maxToolCalls = Number(draft.maxToolCalls);
  const temperature = optionalAmount(draft.temperature);
  if (
    !Number.isFinite(maxContextTokens) ||
    maxContextTokens < 1 ||
    !Number.isFinite(maxInvestigationMinutes) ||
    maxInvestigationMinutes < 1 ||
    maxInvestigationMinutes > MAX_INVESTIGATION_MINUTES ||
    !Number.isFinite(maxToolCalls) ||
    maxToolCalls < 1 ||
    maxToolCalls > 256 ||
    temperature === 'invalid' ||
    (temperature !== null && temperature > MAX_TEMPERATURE)
  ) {
    return null;
  }

  return {
    name: draft.name.trim(),
    description: draft.description.trim() || defaultDescription,
    modelProviderId: draft.providerId || null,
    model: draft.model.trim() || null,
    allowedTools: draft.allowedTools,
    dataScope: {
      environments: draft.environments,
      services: draft.services,
      streams: draft.streams,
      cross_organization: false,
    },
    riskPolicy: {
      l0: draft.l0Policy,
      l1: draft.l1Policy,
      l2: draft.l2Policy,
      l3: draft.l3Policy,
    },
    networkAccess: draft.networkAccess,
    maxContextTokens: Math.round(maxContextTokens),
    maxInvestigationTime: toMicros(Math.round(maxInvestigationMinutes * 60), 's'),
    maxToolCalls: Math.round(maxToolCalls),
    temperature,
    allowBypassPermissions: draft.allowBypassPermissions,
    isDefault: draft.isDefault,
    enabled: draft.enabled,
  };
}

export function profileScopeValues(
  profile: Pick<AgentProfile, 'dataScope'>,
  field: 'environments' | 'services' | 'streams',
): string[] {
  const value = profile.dataScope[field];
  if (Array.isArray(value)) {
    return value.filter((item): item is string => typeof item === 'string');
  }
  return typeof value === 'string' ? parseDelimitedList(value) : [];
}

export function profileRiskPolicy(
  profile: Pick<AgentProfile, 'riskPolicy'>,
  risk: 'l0' | 'l1' | 'l2' | 'l3',
): string {
  const value = profile.riskPolicy[risk];
  if (typeof value === 'string' && value) return value;
  if (risk === 'l0' || risk === 'l1') return 'automatic';
  return risk === 'l2' ? 'approval' : 'two_person_approval';
}
