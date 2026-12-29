package org.opendisplay.opendisplay_studio

import android.app.Activity
import android.content.Intent
import android.net.Uri
import android.os.Bundle
import android.text.InputType
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.widget.AdapterView
import android.widget.ArrayAdapter
import android.widget.Button
import android.widget.CheckBox
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.Spinner
import android.widget.TextView
import org.json.JSONException
import org.json.JSONObject

/**
 * Lightweight native Tasker / MacroDroid / Locale plugin configuration
 * Activity handling `com.twofortyfouram.locale.intent.action.EDIT_SETTING`
 * (`OD-59`).
 *
 * Returns `EXTRA_BUNDLE` + human-readable `EXTRA_STRING_BLURB` so automation
 * users can configure target display, action type (`image` vs `odl`), dither
 * preset, and refresh mode in one tap.
 */
class TaskerPluginEditActivity : Activity() {
    private lateinit var actionTypeSpinner: Spinner
    private lateinit var deviceIdInput: EditText
    private lateinit var imageUriLabel: TextView
    private lateinit var imageUriInput: EditText
    private lateinit var odlJsonLabel: TextView
    private lateinit var odlJsonInput: EditText
    private lateinit var ditherLabel: TextView
    private lateinit var ditherSpinner: Spinner
    private lateinit var refreshSpinner: Spinner
    private lateinit var authorizePushCheckbox: CheckBox
    private lateinit var errorText: TextView

    private val actionTypes = listOf(
        IntentPushContract.ACTION_TYPE_IMAGE,
        IntentPushContract.ACTION_TYPE_ODL,
    )

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        title = "OpenDisplay Studio Push"

        val existing = intent?.getBundleExtra(IntentPushContract.EXTRA_LOCALE_BUNDLE)
        val initialActionType = existing?.getString(IntentPushContract.KEY_ACTION_TYPE)
            ?.trim()
            ?.lowercase()
            ?.takeIf { it in actionTypes }
            ?: IntentPushContract.ACTION_TYPE_IMAGE
        val initialDeviceId = existing?.getString(IntentPushContract.EXTRA_DEVICE_ID).orEmpty()
        val initialImageUri = existing?.getString(IntentPushContract.KEY_IMAGE_URI).orEmpty()
        val initialOdlJson = existing?.getString(IntentPushContract.EXTRA_ODL_JSON).orEmpty()
        val initialDither = existing?.getString(IntentPushContract.EXTRA_DITHER_PRESET)
            ?.trim()
            ?.lowercase()
            ?.takeIf { it in IntentPushContract.SUPPORTED_DITHER_PRESETS }
            ?: IntentPushContract.SUPPORTED_DITHER_PRESETS.first()
        val initialRefresh = existing?.getString(IntentPushContract.EXTRA_REFRESH_MODE)
            ?.trim()
            ?.lowercase()
            ?.takeIf { it in IntentPushContract.SUPPORTED_REFRESH_MODES }
            ?: IntentPushContract.SUPPORTED_REFRESH_MODES.first()

        val density = resources.displayMetrics.density
        val pad = (16 * density).toInt()
        val gap = (10 * density).toInt()

        val root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(pad, pad, pad, pad)
        }

        root.addView(sectionLabel("Action Type"))
        actionTypeSpinner = Spinner(this).apply {
            adapter = ArrayAdapter(
                this@TaskerPluginEditActivity,
                android.R.layout.simple_spinner_dropdown_item,
                listOf("Push Image (content:// URI)", "Push ODL Layout (JSON)"),
            )
            setSelection(actionTypes.indexOf(initialActionType).coerceAtLeast(0))
        }
        root.addView(actionTypeSpinner, fullWidthParams(gap))

        root.addView(sectionLabel("Target Display ID (required)"))
        deviceIdInput = EditText(this).apply {
            hint = "e.g. AA:BB:CC:DD:EE:FF or Kitchen Tag"
            setText(initialDeviceId)
            isSingleLine = true
        }
        root.addView(deviceIdInput, fullWidthParams(gap))

        imageUriLabel = sectionLabel("Image URI (content://...)")
        root.addView(imageUriLabel)
        imageUriInput = EditText(this).apply {
            hint = "content://media/external/images/media/123"
            setText(initialImageUri)
            isSingleLine = true
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_URI
        }
        root.addView(imageUriInput, fullWidthParams(gap))

        odlJsonLabel = sectionLabel("ODL JSON Payload (<= 256 KiB)")
        root.addView(odlJsonLabel)
        odlJsonInput = EditText(this).apply {
            hint = """{"background":"white","elements":[{"type":"text","x":16,"y":16,"value":"Hello"}]}"""
            setText(initialOdlJson)
            minLines = 4
            gravity = Gravity.TOP or Gravity.START
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_MULTI_LINE
        }
        root.addView(odlJsonInput, fullWidthParams(gap))

        ditherLabel = sectionLabel("Dither Preset")
        root.addView(ditherLabel)
        ditherSpinner = Spinner(this).apply {
            adapter = ArrayAdapter(
                this@TaskerPluginEditActivity,
                android.R.layout.simple_spinner_dropdown_item,
                IntentPushContract.SUPPORTED_DITHER_PRESETS,
            )
            setSelection(
                IntentPushContract.SUPPORTED_DITHER_PRESETS
                    .indexOf(initialDither)
                    .coerceAtLeast(0),
            )
        }
        root.addView(ditherSpinner, fullWidthParams(gap))

        root.addView(sectionLabel("Refresh Mode"))
        refreshSpinner = Spinner(this).apply {
            adapter = ArrayAdapter(
                this@TaskerPluginEditActivity,
                android.R.layout.simple_spinner_dropdown_item,
                IntentPushContract.SUPPORTED_REFRESH_MODES,
            )
            setSelection(
                IntentPushContract.SUPPORTED_REFRESH_MODES
                    .indexOf(initialRefresh)
                    .coerceAtLeast(0),
            )
        }
        root.addView(refreshSpinner, fullWidthParams(gap))

        authorizePushCheckbox = CheckBox(this).apply {
            text = "Authorize this Tasker action with Studio's external push token"
            isChecked = IntentPushAuthStore.isEnabled(this@TaskerPluginEditActivity)
        }
        root.addView(authorizePushCheckbox, fullWidthParams(gap))

        errorText = TextView(this).apply {
            setTextColor(0xFFB00020.toInt())
            visibility = View.GONE
        }
        root.addView(errorText, fullWidthParams(gap))

        val buttons = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.END
        }
        val cancelBtn = Button(this).apply {
            text = "Cancel"
            setOnClickListener {
                setResult(RESULT_CANCELED)
                finish()
            }
        }
        val saveBtn = Button(this).apply {
            text = "Save"
            setOnClickListener { saveAndFinish() }
        }
        buttons.addView(cancelBtn)
        buttons.addView(saveBtn)
        root.addView(buttons, fullWidthParams(gap))

        actionTypeSpinner.onItemSelectedListener = object : AdapterView.OnItemSelectedListener {
            override fun onItemSelected(
                parent: AdapterView<*>?,
                view: View?,
                position: Int,
                id: Long,
            ) {
                updateFieldVisibility(actionTypes[position])
            }

            override fun onNothingSelected(parent: AdapterView<*>?) {}
        }
        updateFieldVisibility(initialActionType)

        val scroll = ScrollView(this).apply {
            addView(root)
        }
        setContentView(scroll)
    }

    private fun sectionLabel(text: String): TextView = TextView(this).apply {
        this.text = text
        textSize = 13f
    }

    private fun fullWidthParams(bottomMarginPx: Int): LinearLayout.LayoutParams {
        return LinearLayout.LayoutParams(
            ViewGroup.LayoutParams.MATCH_PARENT,
            ViewGroup.LayoutParams.WRAP_CONTENT,
        ).apply {
            bottomMargin = bottomMarginPx
        }
    }

    private fun updateFieldVisibility(actionType: String) {
        val isImage = actionType == IntentPushContract.ACTION_TYPE_IMAGE
        val imageVis = if (isImage) View.VISIBLE else View.GONE
        val odlVis = if (isImage) View.GONE else View.VISIBLE
        imageUriLabel.visibility = imageVis
        imageUriInput.visibility = imageVis
        ditherLabel.visibility = imageVis
        ditherSpinner.visibility = imageVis
        odlJsonLabel.visibility = odlVis
        odlJsonInput.visibility = odlVis
        errorText.visibility = View.GONE
    }

    private fun showValidationError(message: String) {
        errorText.text = message
        errorText.visibility = View.VISIBLE
    }

    private fun saveAndFinish() {
        val actionType = actionTypes[actionTypeSpinner.selectedItemPosition]
        val (deviceId, deviceErr) = IntentPushContract.normalizeDeviceId(
            deviceIdInput.text?.toString(),
            required = true,
        )
        if (deviceErr != null || deviceId == null) {
            showValidationError(deviceErr ?: "Target Display ID is required")
            return
        }
        if (!authorizePushCheckbox.isChecked) {
            showValidationError("Enable external push authorization to allow Tasker to trigger uploads")
            return
        }
        val pushToken = IntentPushAuthStore.setEnabled(this, true)
            ?: IntentPushAuthStore.regenerateToken(this)

        val refreshMode = IntentPushContract.SUPPORTED_REFRESH_MODES[refreshSpinner.selectedItemPosition]
        val ditherPreset = IntentPushContract.SUPPORTED_DITHER_PRESETS[ditherSpinner.selectedItemPosition]

        val pluginBundle = Bundle().apply {
            putString(IntentPushContract.KEY_ACTION_TYPE, actionType)
            putString(IntentPushContract.EXTRA_DEVICE_ID, deviceId)
            putString(IntentPushContract.EXTRA_PUSH_TOKEN, pushToken)
            putString(IntentPushContract.EXTRA_REFRESH_MODE, refreshMode)
        }

        if (actionType == IntentPushContract.ACTION_TYPE_IMAGE) {
            val uriStr = imageUriInput.text?.toString()?.trim().orEmpty()
            if (uriStr.isEmpty()) {
                showValidationError("Enter a content:// image URI (or a Tasker variable)")
                return
            }
            // Allow Tasker %variable placeholders while still rejecting unsafe
            // explicit schemes like file:// or http://.
            if (!uriStr.startsWith("%")) {
                val parsed = Uri.parse(uriStr)
                if (!IntentPushContract.isAllowedContentUriScheme(parsed.scheme)) {
                    showValidationError("Image URI must use the content:// scheme")
                    return
                }
            }
            pluginBundle.putString(IntentPushContract.KEY_IMAGE_URI, uriStr)
            pluginBundle.putString(IntentPushContract.EXTRA_DITHER_PRESET, ditherPreset)
        } else {
            val rawOdl = odlJsonInput.text?.toString().orEmpty()
            val (validated, err) = IntentPushContract.validateOdlJsonBytes(rawOdl)
            if (err != null || validated == null) {
                showValidationError(err?.second ?: "Invalid ODL JSON payload")
                return
            }
            try {
                JSONObject(validated)
            } catch (jsonErr: JSONException) {
                showValidationError(jsonErr.message ?: "Malformed ODL JSON")
                return
            }
            pluginBundle.putString(IntentPushContract.EXTRA_ODL_JSON, validated)
        }

        val blurb = IntentPushContract.buildTaskerBlurb(
            actionType = actionType,
            deviceId = deviceId,
            ditherPreset = if (actionType == IntentPushContract.ACTION_TYPE_IMAGE) ditherPreset else null,
            refreshMode = refreshMode,
        )
        val resultIntent = Intent().apply {
            putExtra(IntentPushContract.EXTRA_LOCALE_BUNDLE, pluginBundle)
            putExtra(IntentPushContract.EXTRA_LOCALE_BLURB, blurb)
        }
        setResult(RESULT_OK, resultIntent)
        finish()
    }
}
