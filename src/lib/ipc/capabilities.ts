import { invoke } from "@tauri-apps/api/core";
import type { CapabilityMatrix } from "@/lib/types/conversion";

export async function fetchConversionMatrix(): Promise<CapabilityMatrix> {
  return invoke<CapabilityMatrix>("get_conversion_matrix");
}
