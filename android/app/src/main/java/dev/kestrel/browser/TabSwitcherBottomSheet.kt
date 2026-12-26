package dev.kestrel.browser

import android.content.Context
import android.content.res.ColorStateList
import android.view.LayoutInflater
import android.view.ViewGroup
import androidx.core.content.ContextCompat
import androidx.recyclerview.widget.LinearLayoutManager
import androidx.recyclerview.widget.RecyclerView
import com.google.android.material.bottomsheet.BottomSheetDialog
import dev.kestrel.browser.databinding.BottomSheetTabsBinding
import dev.kestrel.browser.databinding.ItemTabBinding

/**
 * Material 3 modal bottom sheet for switching, creating, and closing browser tabs,
 * displaying each tab's engine mode (`Web+Shield` vs `Lite Rust`) and hibernation state.
 */
object TabSwitcherBottomSheet {

    fun show(
        context: Context,
        tabs: List<TabInfo>,
        onSelectTab: (Int) -> Unit,
        onCloseTab: (Int) -> Unit,
        onNewTab: () -> Unit,
    ) {
        val dialog = BottomSheetDialog(context)
        val binding = BottomSheetTabsBinding.inflate(LayoutInflater.from(context))
        dialog.setContentView(binding.root)

        val hibernated = tabs.count { !it.isActive && it.isHibernated }
        val suffix = if (hibernated > 0) " (${tabs.size} · $hibernated hibernated)" else " (${tabs.size})"
        binding.tvTabsTitle.text = context.getString(R.string.tabs_sheet_title) + suffix
        binding.btnNewTab.setOnClickListener {
            dialog.dismiss()
            onNewTab()
        }

        binding.rvTabs.layoutManager = LinearLayoutManager(context)
        binding.rvTabs.adapter = TabAdapter(
            tabs = tabs,
            onSelect = { tabId ->
                dialog.dismiss()
                onSelectTab(tabId)
            },
            onClose = { tabId ->
                dialog.dismiss()
                onCloseTab(tabId)
            },
        )

        dialog.show()
    }

    private class TabAdapter(
        private val tabs: List<TabInfo>,
        private val onSelect: (Int) -> Unit,
        private val onClose: (Int) -> Unit,
    ) : RecyclerView.Adapter<TabAdapter.TabViewHolder>() {

        class TabViewHolder(val binding: ItemTabBinding) : RecyclerView.ViewHolder(binding.root)

        override fun onCreateViewHolder(parent: ViewGroup, viewType: Int): TabViewHolder {
            val binding = ItemTabBinding.inflate(
                LayoutInflater.from(parent.context),
                parent,
                false,
            )
            return TabViewHolder(binding)
        }

        override fun onBindViewHolder(holder: TabViewHolder, position: Int) {
            val tab = tabs[position]
            val ctx = holder.binding.root.context

            holder.binding.tvTabTitle.text =
                tab.title.ifBlank { ctx.getString(R.string.new_tab_title) }
            holder.binding.tvTabUrl.text =
                tab.url.ifBlank { KestrelEngine.START_PAGE_URL }

            // Mode badge: Web+Shield vs Lite Rust
            if (tab.liteMode) {
                holder.binding.tvTabModeBadge.text = ctx.getString(R.string.tab_mode_lite)
                holder.binding.tvTabModeBadge.backgroundTintList = ColorStateList.valueOf(
                    ContextCompat.getColor(ctx, R.color.kestrel_mode_lite_bg),
                )
                holder.binding.tvTabModeBadge.setTextColor(
                    ContextCompat.getColor(ctx, R.color.kestrel_mode_lite_fg),
                )
            } else {
                holder.binding.tvTabModeBadge.text = ctx.getString(R.string.tab_mode_web)
                holder.binding.tvTabModeBadge.backgroundTintList = ColorStateList.valueOf(
                    ContextCompat.getColor(ctx, R.color.kestrel_mode_web_bg),
                )
                holder.binding.tvTabModeBadge.setTextColor(
                    ContextCompat.getColor(ctx, R.color.kestrel_mode_web_fg),
                )
            }

            // State badge: Active vs Hibernated (0 MB) vs Idle Start
            when {
                tab.isActive -> {
                    holder.binding.tvTabStateBadge.text = ctx.getString(R.string.tab_status_active)
                    holder.binding.tvTabStateBadge.backgroundTintList = ColorStateList.valueOf(
                        ContextCompat.getColor(ctx, R.color.kestrel_shield_active_bg),
                    )
                    holder.binding.tvTabStateBadge.setTextColor(
                        ContextCompat.getColor(ctx, R.color.kestrel_shield_active),
                    )
                }

                tab.isHibernated -> {
                    holder.binding.tvTabStateBadge.text =
                        ctx.getString(R.string.tab_status_hibernated)
                    holder.binding.tvTabStateBadge.backgroundTintList = ColorStateList.valueOf(
                        ContextCompat.getColor(ctx, R.color.kestrel_hibernated_bg),
                    )
                    holder.binding.tvTabStateBadge.setTextColor(
                        ContextCompat.getColor(ctx, R.color.kestrel_hibernated_fg),
                    )
                }

                else -> {
                    holder.binding.tvTabStateBadge.text = "Start · 0 MB"
                    holder.binding.tvTabStateBadge.backgroundTintList = ColorStateList.valueOf(
                        ContextCompat.getColor(ctx, R.color.kestrel_hibernated_bg),
                    )
                    holder.binding.tvTabStateBadge.setTextColor(
                        ContextCompat.getColor(ctx, R.color.kestrel_hibernated_fg),
                    )
                }
            }

            val strokeColor = if (tab.isActive) {
                ContextCompat.getColor(ctx, R.color.kestrel_primary)
            } else {
                ContextCompat.getColor(ctx, R.color.kestrel_outline)
            }
            holder.binding.cardTab.strokeColor = strokeColor
            holder.binding.cardTab.strokeWidth = if (tab.isActive) {
                (2f * ctx.resources.displayMetrics.density).toInt()
            } else {
                (1f * ctx.resources.displayMetrics.density).toInt()
            }

            holder.binding.cardTab.setOnClickListener { onSelect(tab.id) }
            holder.binding.btnCloseTab.setOnClickListener { onClose(tab.id) }
        }

        override fun getItemCount(): Int = tabs.size
    }
}
