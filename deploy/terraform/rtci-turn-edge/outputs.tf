output "security_group_id" {
  description = "ID of the hardened rtci-turn edge security group"
  value       = aws_security_group.rtci_turn.id
}

output "launch_template_id" {
  description = "ID of the rtci-turn edge launch template"
  value       = aws_launch_template.rtci_turn.id
}

output "autoscaling_group_name" {
  description = "Name of the rtci-turn edge Auto Scaling Group"
  value       = aws_autoscaling_group.rtci_turn.name
}

output "cloud_init_rendered" {
  description = "Rendered cloud-init user-data for inspection or non-AWS bare-metal provisioning"
  value       = local.cloud_init_rendered
  sensitive   = true
}
