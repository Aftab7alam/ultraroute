
import { getComboById, updateCombo, deleteCombo, getComboByName } from "../../../lib/localDb.js";
import { resetComboRotation } from "../../../../open-sse/services/combo.js";
import {
  normalizeComboStrategy,
  validateComboFields,
  validateComboMembers,
} from "../../../lib/models/comboValidation.js";

// Validate combo name: only a-z, A-Z, 0-9, -, _
const VALID_NAME_REGEX = /^[a-zA-Z0-9_.\-]+$/;

// GET /api/combos/[id] - Get combo by ID
export async function GET_handler(req, res, { params }) {
  try {
    const { id } = await params;
    const combo = await getComboById(id);
    
    if (!combo) {
      return res.status(404).json({ error: "Combo not found" });
    }
    
    return res.json(combo);
  } catch (error) {
    console.log("Error fetching combo:", error);
    return res.status(500).json({ error: "Failed to fetch combo" });
  }
}

// PUT /api/combos/[id] - Update combo
export async function PUT_handler(req, res, { params }) {
  try {
    const { id } = await params;
    const body = req.body || {};
    const prev = await getComboById(id);
    if (!prev) return res.status(404).json({ error: "Combo not found" });

    const fieldsError = validateComboFields(body, { partial: true });
    if (fieldsError) return res.status(400).json({ error: fieldsError });
    
    // Validate name format if provided
    if (Object.prototype.hasOwnProperty.call(body, "name")) {
      if (typeof body.name !== "string" || !body.name || !VALID_NAME_REGEX.test(body.name)) {
        return res.status(400).json({ error: "Name can only contain letters, numbers, -, _ and ." });
      }
      
      // Check if name already exists (exclude current combo)
      const existing = await getComboByName(body.name);
      if (existing && existing.id !== id) {
        return res.status(400).json({ error: "Combo name already exists" });
      }
    }
    
    const name = body.name === undefined ? prev.name : body.name;
    const models = body.models === undefined ? prev.models : body.models;
    const membersError = await validateComboMembers({ id, name, models });
    if (membersError) return res.status(400).json({ error: membersError });

    const updates = { ...body };
    if (updates.strategy !== undefined) updates.strategy = normalizeComboStrategy(updates.strategy);
    if (updates.stepCount !== undefined) updates.stepCount = Number(updates.stepCount);
    const combo = await updateCombo(id, updates);
    
    if (!combo) {
      return res.status(404).json({ error: "Combo not found" });
    }

    // Invalidate rotation state (models/strategy/name may have changed)
    if (prev?.name) resetComboRotation(prev.name);
    if (combo.name && combo.name !== prev?.name) resetComboRotation(combo.name);

    return res.json(combo);
  } catch (error) {
    console.log("Error updating combo:", error);
    return res.status(500).json({ error: "Failed to update combo" });
  }
}

// DELETE /api/combos/[id] - Delete combo
export async function DELETE_handler(req, res, { params }) {
  try {
    const { id } = await params;
    const prev = await getComboById(id);
    const success = await deleteCombo(id);
    
    if (!success) {
      return res.status(404).json({ error: "Combo not found" });
    }

    if (prev?.name) resetComboRotation(prev.name);
    
    return res.json({ success: true });
  } catch (error) {
    console.log("Error deleting combo:", error);
    return res.status(500).json({ error: "Failed to delete combo" });
  }
}
