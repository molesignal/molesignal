import type { InhibitRuleInput } from '@/api/inhibitions';
import { MICROS_PER_SECOND } from '@/lib/duration';
import type { InhibitRule, LabelMatcher } from '@/types/alerting';

/** The buffers in microseconds, bounded as the server bounds them. The form edits them in seconds. */
export const DEFAULT_WAIT = 60 * MICROS_PER_SECOND;
export const MAX_WAIT = 600 * MICROS_PER_SECOND;
export const DEFAULT_LINGER = 120 * MICROS_PER_SECOND;
export const MAX_LINGER = 3600 * MICROS_PER_SECOND;

/** A new rule says the common thing: on one service, the worse incident holds back the lesser ones. */
export function newRuleInput(): InhibitRuleInput {
  return {
    name: '',
    enabled: true,
    source: { matchers: [], minSeverity: null },
    target: { matchers: [], maxSeverity: null },
    equal: ['service'],
    moreSevereOnly: true,
    wait: DEFAULT_WAIT,
    linger: DEFAULT_LINGER,
    comment: '',
  };
}

export function ruleInput(rule: InhibitRule): InhibitRuleInput {
  return {
    name: rule.name,
    enabled: rule.enabled,
    source: { matchers: rule.source.matchers.map((matcher) => ({ ...matcher })), minSeverity: rule.source.minSeverity ?? null },
    target: { matchers: rule.target.matchers.map((matcher) => ({ ...matcher })), maxSeverity: rule.target.maxSeverity ?? null },
    equal: [...rule.equal],
    moreSevereOnly: rule.moreSevereOnly,
    wait: rule.wait,
    linger: rule.linger,
    comment: rule.comment,
  };
}

export const equalFromText = (text: string): string[] => [
  ...new Set(
    text
      .split(',')
      .map((label) => label.trim())
      .filter(Boolean),
  ),
];

const named = (matchers: LabelMatcher[]) => matchers.filter((matcher) => matcher.label.trim() !== '');

/** The rule as it is sent: conditions without a label are rows the form has not filled yet. */
export function cleanInput(input: InhibitRuleInput): InhibitRuleInput {
  return {
    ...input,
    name: input.name.trim(),
    comment: input.comment.trim(),
    source: { ...input.source, matchers: named(input.source.matchers) },
    target: { ...input.target, matchers: named(input.target.matchers) },
  };
}

export type RuleProblem = 'name' | 'no_scope' | 'wait' | 'linger';

const wholeSeconds = (micros: number) => Number.isInteger(micros) && micros % MICROS_PER_SECOND === 0;

/** What keeps a rule from being saved, checked as the server checks it. */
export function ruleProblem(input: InhibitRuleInput): RuleProblem | null {
  const clean = cleanInput(input);

  if (clean.name === '') return 'name';
  // Any incident suppressing every other is never what anyone means.
  if (clean.source.matchers.length === 0 && clean.equal.length === 0) return 'no_scope';
  if (!wholeSeconds(clean.wait) || clean.wait < 0 || clean.wait > MAX_WAIT) return 'wait';
  if (!wholeSeconds(clean.linger) || clean.linger < 0 || clean.linger > MAX_LINGER) return 'linger';
  return null;
}

export type RuleStanding = 'holding' | 'on' | 'off';

export function ruleStanding(rule: Pick<InhibitRule, 'enabled' | 'inhibiting'>): RuleStanding {
  if (!rule.enabled) return 'off';
  return rule.inhibiting > 0 ? 'holding' : 'on';
}
