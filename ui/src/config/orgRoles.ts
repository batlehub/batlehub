/**
 * The three organisation roles (RFC 0015-bis §4.2), strongest first, with the
 * one line the add-member dialog says about each. Keys, resolved at render.
 */
export const ORG_ROLES = [
  { value: "owner", label: "org.roles.owner", hint: "org.roles.ownerHint" },
  { value: "maintainer", label: "org.roles.maintainer", hint: "org.roles.maintainerHint" },
  { value: "member", label: "org.roles.member", hint: "org.roles.memberHint" },
] as const;

export type OrgRole = (typeof ORG_ROLES)[number]["value"];

/** The role's label key; an unknown role is shown as sent. */
export function orgRoleLabel(role: string): string {
  return ORG_ROLES.find((r) => r.value === role)?.label ?? role;
}

/**
 * A member subject as the console shows it, without its kind (shown beside it):
 * `provider:name`, or the bare name for a group with no provider
 * (`group::platform` reads `platform`, never `:platform`).
 */
export function displaySubject(subject: string): string {
  const rest = subject.replace(/^(user|group):/, "");
  return rest.startsWith(":") ? rest.slice(1) : rest;
}

/**
 * §4.3's operator marker on an attached namespace, as an i18n key: a seal
 * first (it disables everything), then `org_grants = false`; `null` when the
 * operator left the organisation's roles in force.
 */
export function operatorMarker(op: { sealed: boolean; org_grants_off: boolean }): string | null {
  if (op.sealed) return "org.namespaces.sealed";
  if (op.org_grants_off) return "org.namespaces.rolesOff";
  return null;
}
