terraform {
  required_version = ">= 1.5.0"

  required_providers {
    aws = {
      source  = "hashicorp/aws"
      version = ">= 5.0"
    }
  }
}

locals {
  common_tags = merge(
    {
      ManagedBy = "terraform"
      Component = "rtci-turn-edge"
      Realm     = var.turn_realm
    },
    var.tags,
  )

  cloud_init_rendered = templatefile("${path.module}/cloud-init.yaml.tftpl", {
    rtci_turn_version          = var.rtci_turn_version
    turn_realm                 = var.turn_realm
    turn_port                  = var.turn_port
    turns_port                 = var.turns_port
    turns_alt_port             = var.turns_alt_port
    min_relay_port             = var.min_relay_port
    max_relay_port             = var.max_relay_port
    metrics_addr               = var.metrics_addr
    drain_timeout_seconds      = var.drain_timeout_seconds
    cert_reload_interval       = var.cert_reload_interval
    user_quota                 = var.user_quota
    total_quota                = var.total_quota
    max_bps                    = var.max_bps
    enable_ebpf                = var.enable_ebpf
    ebpf_iface                 = var.ebpf_iface
    static_auth_secret_ssm_arn = var.static_auth_secret_ssm_arn
    tls_cert_path              = var.tls_cert_path
    tls_key_path               = var.tls_key_path
    alternate_server           = var.alternate_server
  })
}

resource "aws_security_group" "rtci_turn" {
  name_prefix = "${var.name}-sg-"
  description = "Hardened firewall rules for rtci-turn edge relay nodes"
  vpc_id      = var.vpc_id

  # STUN / TURN UDP + TCP (3478)
  ingress {
    description      = "STUN/TURN UDP"
    from_port        = var.turn_port
    to_port          = var.turn_port
    protocol         = "udp"
    cidr_blocks      = var.allowed_client_cidrs
    ipv6_cidr_blocks = var.allowed_client_ipv6_cidrs
  }

  ingress {
    description      = "STUN/TURN TCP"
    from_port        = var.turn_port
    to_port          = var.turn_port
    protocol         = "tcp"
    cidr_blocks      = var.allowed_client_cidrs
    ipv6_cidr_blocks = var.allowed_client_ipv6_cidrs
  }

  # TURNS TLS (5349 and optional 443)
  ingress {
    description      = "TURNS TLS 5349"
    from_port        = var.turns_port
    to_port          = var.turns_port
    protocol         = "tcp"
    cidr_blocks      = var.allowed_client_cidrs
    ipv6_cidr_blocks = var.allowed_client_ipv6_cidrs
  }

  dynamic "ingress" {
    for_each = var.turns_alt_port > 0 ? [var.turns_alt_port] : []
    content {
      description      = "TURNS TLS alternate port (443)"
      from_port        = ingress.value
      to_port          = ingress.value
      protocol         = "tcp"
      cidr_blocks      = var.allowed_client_cidrs
      ipv6_cidr_blocks = var.allowed_client_ipv6_cidrs
    }
  }

  # UDP and RFC 6062 TCP relay port range (49152-65535)
  ingress {
    description      = "TURN UDP relay range"
    from_port        = var.min_relay_port
    to_port          = var.max_relay_port
    protocol         = "udp"
    cidr_blocks      = var.allowed_client_cidrs
    ipv6_cidr_blocks = var.allowed_client_ipv6_cidrs
  }

  ingress {
    description      = "TURN RFC 6062 TCP relay range"
    from_port        = var.min_relay_port
    to_port          = var.max_relay_port
    protocol         = "tcp"
    cidr_blocks      = var.allowed_client_cidrs
    ipv6_cidr_blocks = var.allowed_client_ipv6_cidrs
  }

  # Outbound media + package updates (rtci-turn blocks RFC 1918 / loopback / NAT64 / 6to4 SSRF peers in-process)
  egress {
    description      = "Allow outbound relay traffic"
    from_port        = 0
    to_port          = 0
    protocol         = "-1"
    cidr_blocks      = ["0.0.0.0/0"]
    ipv6_cidr_blocks = ["::/0"]
  }

  tags = merge(local.common_tags, { Name = "${var.name}-sg" })

  lifecycle {
    create_before_destroy = true
  }
}

resource "aws_launch_template" "rtci_turn" {
  name_prefix   = "${var.name}-lt-"
  image_id      = var.ami_id
  instance_type = var.instance_type
  key_name      = var.ssh_key_name != "" ? var.ssh_key_name : null

  vpc_security_group_ids = [aws_security_group.rtci_turn.id]

  dynamic "iam_instance_profile" {
    for_each = var.iam_instance_profile_name != "" ? [var.iam_instance_profile_name] : []
    content {
      name = iam_instance_profile.value
    }
  }

  metadata_options {
    http_endpoint               = "enabled"
    http_tokens                 = "required"
    http_put_response_hop_limit = 1
  }

  user_data = base64encode(local.cloud_init_rendered)

  tag_specifications {
    resource_type = "instance"
    tags          = merge(local.common_tags, { Name = var.name })
  }

  lifecycle {
    create_before_destroy = true
  }
}

resource "aws_autoscaling_group" "rtci_turn" {
  name_prefix         = "${var.name}-asg-"
  desired_capacity    = var.desired_capacity
  min_size            = var.min_size
  max_size            = var.max_size
  vpc_zone_identifier = var.subnet_ids
  health_check_type   = "EC2"

  launch_template {
    id      = aws_launch_template.rtci_turn.id
    version = "$Latest"
  }

  instance_refresh {
    strategy = "Rolling"
    preferences {
      min_healthy_percentage = 100
    }
  }

  dynamic "tag" {
    for_each = local.common_tags
    content {
      key                 = tag.key
      value               = tag.value
      propagate_at_launch = true
    }
  }
}
