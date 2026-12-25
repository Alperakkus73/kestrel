package dev.kestrel.browser

import android.content.Context
import android.view.LayoutInflater
import com.google.android.material.dialog.MaterialAlertDialogBuilder
import dev.kestrel.browser.databinding.DialogSearchSettingsBinding

/**
 * Material 3 dialog for configuring the independent Kestrel Search endpoint and engine toggles.
 */
object SearchSettingsDialog {

    const val ENDPOINT_EMULATOR = "http://10.0.2.2:8080"
    const val ENDPOINT_LOCALHOST = "http://127.0.0.1:8080"
    const val ENDPOINT_OFFLINE = "offline://kestrel"

    data class SettingsResult(
        val searchEndpoint: String,
        val adBlockEnabled: Boolean,
        val hudVisible: Boolean,
    )

    fun show(
        context: Context,
        currentEndpoint: String,
        adBlockEnabled: Boolean,
        hudVisible: Boolean,
        onSave: (SettingsResult) -> Unit,
    ) {
        val binding = DialogSearchSettingsBinding.inflate(LayoutInflater.from(context))
        binding.etSearchEndpoint.setText(currentEndpoint)
        binding.switchAdBlock.isChecked = adBlockEnabled
        binding.switchPerfHud.isChecked = hudVisible

        binding.chipEmulator.setOnClickListener {
            binding.etSearchEndpoint.setText(ENDPOINT_EMULATOR)
        }
        binding.chipLocalhost.setOnClickListener {
            binding.etSearchEndpoint.setText(ENDPOINT_LOCALHOST)
        }
        binding.chipOffline.setOnClickListener {
            binding.etSearchEndpoint.setText(ENDPOINT_OFFLINE)
        }

        MaterialAlertDialogBuilder(context)
            .setTitle(R.string.settings_title)
            .setView(binding.root)
            .setNegativeButton(R.string.action_cancel, null)
            .setPositiveButton(R.string.action_save) { _, _ ->
                val raw = binding.etSearchEndpoint.text?.toString()?.trim().orEmpty()
                val normalized = raw.ifBlank { ENDPOINT_OFFLINE }
                onSave(
                    SettingsResult(
                        searchEndpoint = normalized,
                        adBlockEnabled = binding.switchAdBlock.isChecked,
                        hudVisible = binding.switchPerfHud.isChecked,
                    ),
                )
            }
            .show()
    }
}
