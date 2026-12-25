package dev.kestrel.browser

import android.content.Context
import android.view.LayoutInflater
import android.view.ViewGroup
import androidx.core.content.ContextCompat
import androidx.recyclerview.widget.LinearLayoutManager
import androidx.recyclerview.widget.RecyclerView
import com.google.android.material.bottomsheet.BottomSheetDialog
import dev.kestrel.browser.databinding.BottomSheetTabsBinding
import dev.kestrel.browser.databinding.ItemTabBinding

/**
 * Material 3 modal bottom sheet for switching, creating, and closing browser tabs.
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

        binding.tvTabsTitle.text = context.getString(R.string.tabs_sheet_title) + " (${tabs.size})"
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

            holder.binding.tvTabTitle.text = tab.title.ifBlank { ctx.getString(R.string.new_tab_title) }
            holder.binding.tvTabUrl.text = tab.url.ifBlank { "kestrel://start" }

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
