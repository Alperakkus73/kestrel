package dev.kestrel.browser

import android.content.Context
import android.view.LayoutInflater
import com.google.android.material.dialog.MaterialAlertDialogBuilder
import dev.kestrel.browser.databinding.DialogSearchSettingsBinding

/**
 * Material 3 dialog for configuring global search engines (Kestrel Rust Search + DuckDuckGo,
 * Brave, Mojeek, Startpage, Google), custom Kestrel searchd endpoint, Desktop Site mode,
 * Ultra-Lite Pure-Rust mode, Rust Ad-Shield, Performance HUD, and instant RAM trim.
 */
object SearchSettingsDialog {

    const val ENDPOINT_EMULATOR = "http://10.0.2.2:8080"
    const val ENDPOINT_LOCALHOST = "http://127.0.0.1:8080"
    const val ENDPOINT_OFFLINE = "offline://kestrel"

    data class SettingsResult(
        val searchProvider: SearchProvider,
        val searchEndpoint: String,
        val desktopMode: Boolean,
        val liteMode: Boolean,
        val adBlockEnabled: Boolean,
        val hudVisible: Boolean,
    )

    fun show(
        context: Context,
        currentProvider: SearchProvider,
        currentEndpoint: String,
        desktopMode: Boolean,
        liteMode: Boolean,
        adBlockEnabled: Boolean,
        hudVisible: Boolean,
        onGoHome: () -> Unit,
        onTrimRamNow: () -> Unit,
        onSave: (SettingsResult) -> Unit,
    ) {
        val binding = DialogSearchSettingsBinding.inflate(LayoutInflater.from(context))

        val initialChipId = when (currentProvider) {
            SearchProvider.KESTREL -> R.id.chipProviderKestrel
            SearchProvider.DUCKDUCKGO -> R.id.chipProviderDuckDuckGo
            SearchProvider.BRAVE -> R.id.chipProviderBrave
            SearchProvider.MOJEEK -> R.id.chipProviderMojeek
            SearchProvider.STARTPAGE -> R.id.chipProviderStartpage
            SearchProvider.GOOGLE -> R.id.chipProviderGoogle
        }
        binding.chipSearchProviders.check(initialChipId)
        binding.etSearchEndpoint.setText(currentEndpoint)
        binding.switchDesktopMode.isChecked = desktopMode
        binding.switchLiteMode.isChecked = liteMode
        binding.switchAdBlock.isChecked = adBlockEnabled
        binding.switchPerfHud.isChecked = hudVisible

        binding.chipEmulator.setOnClickListener {
            binding.etSearchEndpoint.setText(ENDPOINT_EMULATOR)
            binding.chipSearchProviders.check(R.id.chipProviderKestrel)
        }
        binding.chipLocalhost.setOnClickListener {
            binding.etSearchEndpoint.setText(ENDPOINT_LOCALHOST)
            binding.chipSearchProviders.check(R.id.chipProviderKestrel)
        }
        binding.chipOffline.setOnClickListener {
            binding.etSearchEndpoint.setText(ENDPOINT_OFFLINE)
        }

        val dialog = MaterialAlertDialogBuilder(context)
            .setTitle(R.string.settings_title)
            .setView(binding.root)
            .setNegativeButton(R.string.action_cancel, null)
            .setPositiveButton(R.string.action_save) { _, _ ->
                val selectedProvider = when (binding.chipSearchProviders.checkedChipId) {
                    R.id.chipProviderKestrel -> SearchProvider.KESTREL
                    R.id.chipProviderBrave -> SearchProvider.BRAVE
                    R.id.chipProviderMojeek -> SearchProvider.MOJEEK
                    R.id.chipProviderStartpage -> SearchProvider.STARTPAGE
                    R.id.chipProviderGoogle -> SearchProvider.GOOGLE
                    else -> SearchProvider.DUCKDUCKGO
                }
                val rawEndpoint = binding.etSearchEndpoint.text?.toString()?.trim().orEmpty()
                val normalizedEndpoint = rawEndpoint.ifBlank { ENDPOINT_OFFLINE }
                onSave(
                    SettingsResult(
                        searchProvider = selectedProvider,
                        searchEndpoint = normalizedEndpoint,
                        desktopMode = binding.switchDesktopMode.isChecked,
                        liteMode = binding.switchLiteMode.isChecked,
                        adBlockEnabled = binding.switchAdBlock.isChecked,
                        hudVisible = binding.switchPerfHud.isChecked,
                    ),
                )
            }
            .create()

        binding.btnGoHome.setOnClickListener {
            dialog.dismiss()
            onGoHome()
        }

        binding.btnTrimRam.setOnClickListener {
            dialog.dismiss()
            onTrimRamNow()
        }

        dialog.show()
    }
}
