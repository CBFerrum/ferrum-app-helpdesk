// Voicemail: which Telecom number's voicemail makes tickets. The setting is the connector's (the field exists only where
// Helpdesk and Telecom are both installed and the connector is on); without it this says what to install.

import { t } from "@ferrum/client";
import { ListSkeleton, StatePanel } from "@ferrum/kit";
import { useEntityMeta } from "@ferrum/records";
import { LoadFailed } from "../states";
import { SettingsCard } from "./Parts";
import type { FieldSpec } from "./form";

const FIELD = "sup_voicemail_sender";

export function Voicemail() {
  const meta = useEntityMeta("SupportSettings");
  if (meta.error) return <LoadFailed error={meta.error} onRetry={() => void meta.refetch()} />;
  if (!meta.data) return <ListSkeleton rows={2} />;
  if (!meta.data.fields.some((f) => f.name === FIELD)) {
    return (
      <StatePanel kind="empty" title={t("Voicemail needs Telecom")}>
        {t("Install Telecom and the Helpdesk and Telecom connector to turn a caller's voicemail into a ticket with its recording.")}
      </StatePanel>
    );
  }
  const spec: FieldSpec[] = [
    {
      name: FIELD,
      label: t("Voicemail number"),
      kind: "link",
      to: "TelecomSender",
      hint: t("A recording left on a call to this number opens a ticket with the recording on it. Give the number a script that greets and records, in Telecom. Empty: no ticket is made from a call."),
    },
  ];
  return <SettingsCard title={t("Voicemail")} intro={t("Calls to your support number, answered by a script, become tickets.")} spec={spec} />;
}
