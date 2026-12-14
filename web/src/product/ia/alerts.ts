import { Bell, BellPlus, CalendarClock, Siren } from 'lucide-react';

import type {
  ProductBreadcrumbItem,
  ProductRouteMeta,
} from '../ia';

type RouteInput = ProductRouteMeta;

/**
 * The reliability modules that came out of Alerts: Alerts finds and quiets what fires, Incidents is
 * what someone handles (incidents and issues, their review, and how they are run), On-call is who
 * answers.
 */
export const ALERT_PRODUCT_ROUTES = [
  route({
    id: 'incidents',
    path: '/incidents',
    labelKey: 'incidents',
    group: 'reliability',
    icon: Siren,
    owner: 'incidents',
    emptyStateStrategy: 'query-first',
    nav: true,
  }),
  route({
    id: 'alerts',
    path: '/alerts',
    labelKey: 'alerts',
    group: 'reliability',
    icon: Bell,
    owner: 'alerts',
    emptyStateStrategy: 'create-first',
    nav: true,
  }),
  route({
    id: 'oncall',
    path: '/oncall',
    labelKey: 'oncall',
    group: 'reliability',
    icon: CalendarClock,
    owner: 'oncall',
    emptyStateStrategy: 'create-first',
    nav: true,
  }),
  route({
    id: 'incident.list',
    path: '/incidents/list',
    labelKey: 'breadcrumbs.incident_list',
    group: 'reliability',
    icon: Siren,
    owner: 'incidents',
    emptyStateStrategy: 'query-first',
  }),
  route({
    id: 'incident.detail',
    path: '/incidents/detail/:id',
    labelKey: 'breadcrumbs.incident_detail',
    group: 'reliability',
    icon: Siren,
    owner: 'incidents',
    emptyStateStrategy: 'query-first',
    breadcrumbs: [crumb('incidents', '/incidents/list'), crumb('breadcrumbs.incident_detail')],
    backTo: '/incidents/list',
  }),
  route({
    id: 'alert.rules',
    path: '/alerts/rules',
    labelKey: 'breadcrumbs.alert_rules',
    group: 'reliability',
    icon: Bell,
    owner: 'alerts',
    emptyStateStrategy: 'create-first',
  }),
  route({
    id: 'alert.rule.new',
    path: '/alerts/rules/new',
    labelKey: 'breadcrumbs.alert_rule_new',
    group: 'reliability',
    icon: BellPlus,
    owner: 'alerts',
    emptyStateStrategy: 'create-first',
    breadcrumbs: [
      crumb('alerts', '/alerts'),
      crumb('breadcrumbs.alert_rules', '/alerts/rules'),
      crumb('breadcrumbs.alert_rule_new'),
    ],
    backTo: '/alerts/rules',
  }),
  route({
    id: 'alert.rule.edit',
    path: '/alerts/rules/:id/edit',
    labelKey: 'breadcrumbs.alert_rule_edit',
    group: 'reliability',
    icon: Bell,
    owner: 'alerts',
    emptyStateStrategy: 'create-first',
    breadcrumbs: [
      crumb('alerts', '/alerts'),
      crumb('breadcrumbs.alert_rules', '/alerts/rules'),
      crumb('breadcrumbs.alert_rule_edit'),
    ],
    backTo: '/alerts/rules',
  }),
  route({
    id: 'oncall.schedule.detail',
    path: '/oncall/schedules/:id',
    labelKey: 'breadcrumbs.oncall_schedule_detail',
    group: 'reliability',
    icon: CalendarClock,
    owner: 'oncall',
    emptyStateStrategy: 'query-first',
    breadcrumbs: [
      crumb('oncall', '/oncall'),
      crumb('breadcrumbs.oncall_schedules', '/oncall/schedules'),
      crumb('breadcrumbs.oncall_schedule_detail'),
    ],
  }),
  route({
    id: 'anomaly.new',
    path: '/alerts/anomaly/add',
    labelKey: 'breadcrumbs.anomaly_new',
    group: 'reliability',
    icon: BellPlus,
    owner: 'alerts',
    emptyStateStrategy: 'create-first',
    breadcrumbs: [crumb('alerts', '/alerts'), crumb('breadcrumbs.anomaly_new')],
    backTo: '/alerts',
  }),
  route({
    id: 'anomaly.edit',
    path: '/alerts/anomaly/edit/:id',
    labelKey: 'breadcrumbs.anomaly_edit',
    group: 'reliability',
    icon: Bell,
    owner: 'alerts',
    emptyStateStrategy: 'create-first',
    breadcrumbs: [crumb('alerts', '/alerts'), crumb('breadcrumbs.anomaly_edit')],
    backTo: '/alerts',
  }),
  route({
    id: 'semantic.groups',
    path: '/alerts/noise/groups',
    labelKey: 'breadcrumbs.semantic_groups',
    group: 'reliability',
    icon: Bell,
    owner: 'alerts',
    emptyStateStrategy: 'create-first',
  }),
  route({
    id: 'import.semantic.groups',
    path: '/alerts/noise/groups/import',
    labelKey: 'breadcrumbs.semantic_groups',
    group: 'reliability',
    icon: Bell,
    owner: 'alerts',
    emptyStateStrategy: 'create-first',
  }),
] as const satisfies readonly ProductRouteMeta[];

function route<const T extends RouteInput>(value: T): T {
  return value;
}

function crumb(labelKey: string, to?: string): ProductBreadcrumbItem {
  return to ? { labelKey, to } : { labelKey };
}
