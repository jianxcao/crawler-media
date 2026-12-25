import { useParams } from "react-router-dom";

import { PluginDetailView } from "@/components/plugins/PluginDetailView";
import { NotFound } from "@/src/not-found";

export default function PluginAppRoutePage() {
  const { pluginId = "", surfaceId } = useParams();
  if (!pluginId) return <NotFound />;
  return <PluginDetailView key={pluginId} pluginId={pluginId} preferredSurfaceId={surfaceId} />;
}
